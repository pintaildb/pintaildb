//! `list` without GROUP BY gives on many threads what it gives on one: every value, in the order of the input.

use pintaildb::{Connection, Database};

fn row(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!(result.row_count(), 1, "{sql}");
    (0..result.column_count())
        .map(|column| result.value(column, 0).try_to_string().unwrap_or("NULL".into()))
        .collect()
}

/// Values of each kind, with NULLs at each level: numbers, short and long texts, and what is made of them.
const VALUES: [&str; 22] = [
    "i",
    "n",
    "b",
    "s",
    "w",
    "CASE WHEN i % 3 > 0 THEN w END",
    "m",
    "i::DOUBLE / 7",
    "i::HUGEINT",
    "INTERVAL (i) MINUTE",
    "'2020-01-01'::DATE + n",
    "{'a': i, 'b': s}",
    "CASE WHEN i % 4 > 0 THEN {'a': n, 's': w, 'w': [w, s, NULL]} END",
    "{'inner': {'n': n, 'b': b}, 'm': m}",
    "CASE WHEN i % 3 > 0 THEN [n, i, NULL][:i % 4] END",
    "[{'n': n}, NULL, {'n': i, 'm': n + 1}]",
    "CASE WHEN i % 6 > 0 THEN [i, n]::BIGINT[2] END",
    "[{'s': s}, NULL]::STRUCT(s VARCHAR)[2]",
    "MAP {i: s, -i - 1: w}",
    "union_value(k := i)::UNION(k BIGINT, v VARCHAR)",
    "CASE WHEN i % 1000 > 0 THEN NULL ELSE [[w], [], NULL, [NULL, s]] END",
    "{'x': NULL::INTEGER}",
];

/// `n` and `s` have NULLs, `w` is too long to be inlined.
fn table(connection: &mut Connection) {
    connection.query("SET threads = 1").unwrap();
    connection
        .query(
            "CREATE TABLE t AS SELECT i, CASE WHEN i % 5 > 0 THEN (hash(i) % 90001)::INTEGER END AS n, \
             (i % 2 = 0) AS b, \
             CASE WHEN i % 7 > 0 THEN (hash(i) % 1000)::VARCHAR END AS s, \
             'a text that is not inlined ' || (hash(i) % 500) AS w, (hash(i) % 100000)::DECIMAL(9, 2) AS m \
             FROM range(300000) r(i)",
        )
        .unwrap();
}

/// `sql` gives on 1, 2 and 8 threads what `expected`, asked on one, gives.
fn check(connection: &mut Connection, sql: &str, expected: &str) {
    connection.query("SET threads = 1").unwrap();
    let one = row(connection, expected);
    for threads in [1, 2, 8] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        assert!(row(connection, sql) == one, "{threads} threads: {sql}");
    }
}

#[test]
fn threads_give_what_one_gives() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    table(&mut c);
    for from in ["t", "t WHERE i % 13 < 2", "t WHERE i = 299999", "t WHERE i < 0"] {
        // with a FILTER, each row goes into the list on its own
        let lists = |filter: &str| {
            let list = |value: &&str| format!("hash(list({value}){filter}), len(list({value}){filter})");
            format!(
                "SELECT {} FROM {from}",
                VALUES.iter().map(list).collect::<Vec<_>>().join(", ")
            )
        };
        check(&mut c, &lists(""), &lists(" FILTER (i >= 0)"));
    }
}

/// The values themselves, not only what the ways agree on.
#[test]
fn lists_have_each_value_in_its_place() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    table(&mut c);
    for threads in [1, 8] {
        c.query(&format!("SET threads = {threads}")).unwrap();
        let sql = "WITH l AS (SELECT list({'i': i, 'n': n, 's': s, 'w': w, 'l': [w, NULL, s]}) AS l FROM t), \
                   v AS (SELECT unnest(l) AS v, generate_subscripts(l, 1) - 1 AS place FROM l) \
                   SELECT count(*), count(*) FILTER (v.i = place AND v.n IS NOT DISTINCT FROM t.n \
                     AND v.s IS NOT DISTINCT FROM t.s AND v.w = t.w AND v.l IS NOT DISTINCT FROM [t.w, NULL, t.s]) \
                   FROM v JOIN t ON t.i = v.i";
        assert_eq!(row(&mut c, sql), ["300000", "300000"], "{threads} threads");
        // the list lives on in a table, and in what is made of it
        c.query("CREATE OR REPLACE TABLE kept AS SELECT list(w) AS w, list(s) AS s, list({'w': w}) AS x FROM t")
            .unwrap();
        let sql = "SELECT (SELECT count(*) FROM (SELECT unnest(w) AS w, unnest(s) AS s, unnest(x) AS x FROM kept) k \
                     POSITIONAL JOIN t WHERE k.w = t.w AND k.s IS NOT DISTINCT FROM t.s AND k.x.w = t.w), \
                   (SELECT len(w[1000:200000]) FROM kept), \
                   (SELECT w[-1] = (SELECT w FROM t WHERE i = 299999) FROM kept)";
        assert_eq!(row(&mut c, sql), ["300000", "199001", "true"], "{threads} threads");
    }
}

/// Beside other aggregates, and over inputs that are more than one pipeline.
#[test]
fn lists_beside_others_and_over_other_inputs() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    table(&mut c);
    for list in [
        "hash(list(i)), sum(i), count(n), avg(m), min(w)",
        "hash(list(i)), first(n), last(w), any_value(s), arg_max(i, m), arg_min(w, n)",
        "hash(list(i)), approx_quantile(m, 0.5)",
        "hash(list(i)), median(n), hash(string_agg(s, ','))",
        "hash(list(i)), hash(list(i ORDER BY m, i)), count(DISTINCT n)",
        "hash(list(i)), hash(list(w) FILTER (i % 3 = 1)), hash(list({'i': i, 's': s}) FILTER (i % 3 = 1))",
        "hash(list(DISTINCT b ORDER BY b)), hash(list(i))",
    ] {
        let sql = format!("SELECT {list} FROM t");
        check(&mut c, &sql, &sql);
    }
    let lists = "SELECT hash(list(i)), hash(list({'i': i, 'w': w})), count(*) FROM";
    for from in [
        "(SELECT * FROM t UNION ALL SELECT * FROM t WHERE i % 2 = 0)",
        "(SELECT * FROM t ORDER BY m, i)",
        "(SELECT * FROM t ORDER BY i LIMIT 200000 OFFSET 7)",
        "(SELECT i, w FROM t JOIN (SELECT i AS j FROM t WHERE i % 5 = 0) ON i = j)",
        "(SELECT unnest([i, -i]) AS i, w FROM t)",
    ] {
        let sql = format!("{lists} {from}");
        check(&mut c, &sql, &sql);
    }
    // of a RIGHT or FULL join, or a CTE that is read twice, all rows are there, whatever their order
    let sorted = "SELECT hash(list_sort(list(i))), count(*) FROM";
    for from in [
        "(SELECT coalesce(a.i, -b.i) AS i FROM (FROM t WHERE i % 3 = 0) a \
         FULL JOIN (FROM t WHERE i % 5 = 0) b ON a.i = b.i)",
        "(SELECT b.i FROM (FROM t WHERE i % 7 = 0) a RIGHT JOIN t b ON a.i = b.i)",
    ] {
        let sql = format!("{sorted} {from}");
        check(&mut c, &sql, &sql);
    }
    let sql = "WITH c AS MATERIALIZED (SELECT i, w FROM t WHERE i % 3 = 0) \
               SELECT (SELECT hash(list_sort(list(i))) FROM c), (SELECT hash(list_sort(list(w))) FROM c), \
               (SELECT count(*) FROM c)";
    check(&mut c, sql, sql);
}

/// What the lists take counts for the memory limit, and is given back when the query is done.
#[test]
fn lists_and_the_memory_limit() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    table(&mut c);
    for threads in [1, 8] {
        c.query(&format!("SET threads = {threads}")).unwrap();
        c.query("SET memory_limit = '100MB'").unwrap();
        for _ in 0..12 {
            assert_eq!(
                row(&mut c, "SELECT len(list(i)), len(list(w)) FROM t"),
                ["300000", "300000"]
            );
        }
        let sql = "SELECT len(list({'i': i, 'w': w || i})) FROM t, range(20)";
        let error = c.query(sql).err().expect("more than the limit").to_string();
        assert!(error.contains("Out of Memory"), "{threads} threads: {error}");
        assert_eq!(row(&mut c, "SELECT len(list(w)) FROM t"), ["300000"]);
        c.query("RESET memory_limit").unwrap();
    }
}
