//! A join that builds from a table on a key which is also, through the joins of its other side, the key of a small
//! filtered table reads only the rows of its table with a key of that one (`optimizer/transitive_semi_join.rs`, TPC-H
//! Q5: the suppliers of the nations of a region). Its rows must be those of the plan without that, which
//! `disabled_optimizers = 'join_filter_pushdown'` gives, with NULLs, duplicates, keys of other types and collations,
//! every join type, on one thread and on several, and with builds that go to files.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut rows: Vec<Vec<String>> = (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect()
        })
        .collect();
    rows.sort();
    rows
}

/// How many semi joins the plan of `sql` has.
fn semi_joins(connection: &mut Connection, sql: &str) -> usize {
    let plan = rows(connection, &format!("EXPLAIN {sql}"));
    plan.concat().concat().matches("Join Type: SEMI").count()
}

/// As TPC-H's, with NULLs in both keys of `supplier` and in the nations of `customer`, and two nations of one key.
fn fill(connection: &mut Connection) {
    for sql in [
        "CREATE TABLE region AS SELECT i::INTEGER AS rk, ['AFRICA', 'AMERICA', 'ASIA', 'EUROPE', 'NONE'][i + 1] AS rname \
         FROM range(5) r(i)",
        "CREATE TABLE nation AS SELECT CASE WHEN i = 25 THEN 2 WHEN i > 25 THEN NULL ELSE i END::INTEGER AS nk, \
         (i % 5)::INTEGER AS nrk, 'N' || i AS nname FROM range(28) r(i)",
        "CREATE TABLE supplier AS SELECT CASE WHEN i % 97 = 0 THEN NULL ELSE i END::BIGINT AS sk, \
         CASE WHEN i % 31 = 0 THEN NULL ELSE i * 7 % 27 END::INTEGER AS snk, (i * 7 % 27)::BIGINT AS wide, \
         CASE WHEN i % 2 = 0 THEN 'n' ELSE 'N' END || (i * 7 % 27) AS sname, i % 11 AS s_other \
         FROM range(12000) r(i)",
        "CREATE TABLE customer AS SELECT i::BIGINT AS ck, CASE WHEN i % 41 = 0 THEN NULL ELSE i % 26 END::INTEGER AS cnk, \
         'N' || (i % 26) AS cname FROM range(3000) r(i)",
        "CREATE TABLE orders AS SELECT i::BIGINT AS ok, (i * 13 % 3100)::BIGINT AS ock, i % 7 AS year FROM range(30000) r(i)",
        "CREATE TABLE lineitem AS SELECT (i / 4)::BIGINT AS lok, CASE WHEN i % 53 = 0 THEN NULL \
         ELSE i * 17 % 12500 END::BIGINT AS lsk, (i % 1000)::DECIMAL(15, 2) AS price FROM range(120000) r(i)",
    ] {
        connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

const Q5: &str = "SELECT nname, sum(price), count(*) FROM customer, orders, lineitem, supplier, nation, region \
    WHERE ck = ock AND lok = ok AND lsk = sk AND cnk = snk AND snk = nk AND nrk = rk AND rname = 'ASIA' \
    GROUP BY nname";

/// Runs each query with and without the filters of joins, under each of `settings`.
fn check(connection: &mut Connection, queries: &[&str], settings: &[&str]) {
    for sql in queries {
        connection
            .query("SET disabled_optimizers = 'join_filter_pushdown'")
            .unwrap();
        assert_eq!(semi_joins(connection, Q5), 0);
        let expected = rows(connection, sql);
        assert!(!expected.is_empty(), "{sql}");
        connection.query("SET disabled_optimizers = ''").unwrap();
        for setting in settings {
            connection.query(setting).unwrap_or_else(|e| panic!("{setting}: {e}"));
            assert_eq!(rows(connection, sql), expected, "{setting}: {sql}");
        }
    }
}

#[test]
fn the_build_side_keeps_the_keys_of_the_other_side() {
    let database = Database::open_in_memory().unwrap();
    let connection = &mut database.connect().unwrap();
    fill(connection);
    assert_eq!(semi_joins(connection, Q5), 1);
    // nothing to gain: no filter, and one that keeps every nation
    let unfiltered = Q5.replace("AND rname = 'ASIA'", "");
    assert_eq!(semi_joins(connection, &unfiltered), 0);
    let joined = "FROM customer JOIN orders ON ck = ock JOIN lineitem ON lok = ok";
    let queries = [
        Q5.to_owned(),
        unfiltered,
        // a predicate of both sides beside the keys
        Q5.replace("GROUP BY", "AND s_other > ck % 9 GROUP BY"),
        // a filter on the suppliers of their own, and one on the nations
        Q5.replace("GROUP BY", "AND s_other = 4 AND year = 3 GROUP BY"),
        Q5.replace("rname = 'ASIA'", "nk IN (2, 9)"),
        // the suppliers' rows themselves
        Q5.replace("nname, sum(price), count(*)", "sk, nname, sum(price)")
            .replace("GROUP BY nname", "GROUP BY sk, nname"),
        // outer and other joins above, where suppliers with no match stay, or say what is left out
        format!(
            "SELECT sk, snk, count(ck) {joined} JOIN nation ON cnk = nk JOIN region ON nrk = rk AND rname = 'ASIA' \
             RIGHT JOIN supplier ON lsk = sk AND cnk = snk GROUP BY sk, snk"
        ),
        format!(
            "SELECT ck, sk, count(*) {joined} JOIN nation ON cnk = nk AND nname LIKE 'N1%' \
             LEFT JOIN supplier ON lsk = sk AND cnk = snk GROUP BY ck, sk"
        ),
        format!(
            "SELECT sk, ck, count(*) {joined} JOIN nation ON cnk = nk AND nname LIKE 'N1%' \
             FULL JOIN supplier ON lsk = sk AND cnk = snk GROUP BY ck, sk"
        ),
        format!(
            "SELECT nname, count(*) {joined} JOIN nation ON cnk = nk AND nname LIKE 'N1%' \
             WHERE NOT EXISTS (SELECT 1 FROM supplier WHERE lsk = sk AND cnk = snk) GROUP BY nname"
        ),
        format!(
            "SELECT nname, count(*) {joined} JOIN nation ON cnk = nk AND nname LIKE 'N1%' \
             WHERE EXISTS (SELECT 1 FROM supplier WHERE lsk = sk AND cnk = snk) GROUP BY nname"
        ),
        // the nations by an outer join: a customer without one keeps its suppliers
        format!(
            "SELECT nname, count(*) {joined} LEFT JOIN (SELECT * FROM nation WHERE nname LIKE 'N1%') n ON cnk = nk \
             JOIN supplier ON lsk = sk AND cnk = snk GROUP BY nname"
        ),
        // NULLs that are equal
        format!(
            "SELECT nname, count(*) {joined} JOIN nation ON cnk IS NOT DISTINCT FROM nk AND nname > 'N2' \
             JOIN supplier ON lsk = sk AND cnk IS NOT DISTINCT FROM snk GROUP BY nname"
        ),
        // keys of another type, and texts, equal in a collation
        Q5.replace("cnk = snk AND snk = nk", "cnk = wide AND cnk = nk"),
        format!(
            "SELECT nname, count(*) {joined} JOIN nation ON cname = nname AND nrk = 2 \
             JOIN supplier ON lsk = sk AND cname = sname COLLATE NOCASE GROUP BY nname"
        ),
        // the same suppliers twice
        "SELECT count(*), sum(a.sk), sum(b.sk) FROM nation JOIN region ON nrk = rk AND rname = 'ASIA' \
         JOIN customer ON cnk = nk JOIN supplier a ON a.snk = nk AND a.sk = ck \
         JOIN supplier b ON b.snk = a.snk AND b.sk = a.sk + 27"
            .to_owned(),
    ];
    let queries: Vec<&str> = queries.iter().map(String::as_str).collect();
    check(connection, &queries, &["SET threads = 1", "SET threads = 8"]);
}

#[test]
fn builds_in_files_and_exchanges() {
    let database = Database::open_in_memory().unwrap();
    let connection = &mut database.connect().unwrap();
    fill(connection);
    let settings = ["SET debug_force_external = true", "SET memory_limit = '60MB'"];
    check(connection, &[Q5], &settings);
}

/// The copy of the nations reads what the rest of the query reads: the rows of the transaction, changed or not yet
/// committed.
#[test]
fn rows_of_the_transaction() {
    let database = Database::open_in_memory().unwrap();
    let connection = &mut database.connect().unwrap();
    fill(connection);
    connection.query("BEGIN").unwrap();
    connection
        .query("UPDATE nation SET nrk = 2 WHERE nname IN ('N3', 'N14')")
        .unwrap();
    connection.query("DELETE FROM nation WHERE nname = 'N7'").unwrap();
    connection
        .query("UPDATE supplier SET snk = 3 WHERE s_other = 5")
        .unwrap();
    assert_eq!(semi_joins(connection, Q5), 1);
    check(connection, &[Q5], &["SET threads = 1", "SET threads = 8"]);
    let names: Vec<String> = rows(connection, Q5).into_iter().map(|row| row[0].clone()).collect();
    assert!(names.contains(&"N3".to_owned()) && !names.contains(&"N7".to_owned()));
    connection.query("ROLLBACK").unwrap();
    let names: Vec<String> = rows(connection, Q5).into_iter().map(|row| row[0].clone()).collect();
    assert!(!names.contains(&"N3".to_owned()) && names.contains(&"N7".to_owned()));
}

/// The rows of a statement that also writes them.
#[test]
fn a_table_that_is_written() {
    let database = Database::open_in_memory().unwrap();
    let connection = &mut database.connect().unwrap();
    fill(connection);
    let sums = "SELECT count(*), sum(sk) FROM supplier";
    let before = rows(connection, sums);
    let insert = "INSERT INTO supplier SELECT sk + 100000, snk, wide, sname, s_other FROM customer, orders, lineitem, \
         supplier, nation, region WHERE ck = ock AND lok = ok AND lsk = sk AND cnk = snk AND snk = nk AND nrk = rk \
         AND rname = 'ASIA'";
    let mut after = Vec::new();
    for disabled in ["join_filter_pushdown", ""] {
        connection.query("BEGIN").unwrap();
        connection
            .query(&format!("SET disabled_optimizers = '{disabled}'"))
            .unwrap();
        connection.query(insert).unwrap();
        after.push(rows(connection, sums));
        connection.query("ROLLBACK").unwrap();
    }
    assert_eq!(after[0], after[1]);
    assert_ne!(after[0], before);
}

/// Others can change the tables of another database while the query runs, which has the lock of its own alone: then the
/// nations that it read a second time could be others than those it joins with.
#[test]
fn tables_of_another_database_are_read_once() {
    let database = Database::open_in_memory().unwrap();
    let connection = &mut database.connect().unwrap();
    fill(connection);
    connection.query("ATTACH ':memory:' AS second").unwrap();
    for table in ["region", "nation", "supplier", "customer", "orders", "lineitem"] {
        connection
            .query(&format!("CREATE TABLE second.{table} AS FROM {table}"))
            .unwrap();
    }
    let expected = rows(connection, Q5);
    assert_eq!(semi_joins(connection, Q5), 1);
    for table in ["supplier, nation, region", "orders, lineitem", "customer, orders"] {
        let sql = Q5.replace(table, &format!("second.{table}"));
        assert_ne!(sql, Q5);
        assert_eq!(semi_joins(connection, &sql), 0, "{sql}");
        assert_eq!(rows(connection, &sql), expected, "{sql}");
    }
    // the database in use is the statement's own
    connection.query("USE second").unwrap();
    assert_eq!(semi_joins(connection, Q5), 1);
    assert_eq!(rows(connection, Q5), expected);
}

/// With `USE second` the first database is another one, which others may change while the query runs.
#[test]
fn the_first_database_is_read_once_while_another_is_in_use() {
    let database = Database::open_in_memory().unwrap();
    let connection = &mut database.connect().unwrap();
    fill(connection);
    let sql = Q5.replace("nation, region", "memory.nation, region");
    assert_ne!(sql, Q5);
    assert_eq!(semi_joins(connection, &sql), 1);
    let expected = rows(connection, Q5);
    connection.query("ATTACH ':memory:' AS second").unwrap();
    for table in ["region", "nation", "supplier", "customer", "orders", "lineitem"] {
        connection
            .query(&format!("CREATE TABLE second.{table} AS FROM {table}"))
            .unwrap();
    }
    connection.query("USE second").unwrap();
    assert_eq!(semi_joins(connection, Q5), 1);
    assert_eq!(semi_joins(connection, &sql), 0);
    assert_eq!(rows(connection, &sql), expected);

    // the nations go to the next region and back: the result is that of one or the other
    let (on, back) = (
        "UPDATE nation SET nrk = (nrk + 1) % 5",
        "UPDATE nation SET nrk = (nrk + 4) % 5",
    );
    let mut other = database.connect().unwrap();
    other.query(on).unwrap();
    let moved = rows(connection, &sql);
    other.query(back).unwrap();
    assert_ne!(moved, expected);
    assert_eq!(rows(connection, &sql), expected);
    // (a number of rounds, so that it ends if the queries fail)
    let writer = std::thread::spawn(move || {
        for _ in 0..200 {
            other.query(on).unwrap();
            other.query(back).unwrap();
        }
    });
    while !writer.is_finished() {
        let got = rows(connection, &sql);
        assert!(got == expected || got == moved, "{got:?}");
    }
    writer.join().unwrap();
}
