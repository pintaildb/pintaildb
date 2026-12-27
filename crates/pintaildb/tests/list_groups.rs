//! `list` and `string_agg` with GROUP BY give on many threads, and when their groups go to files, what they give on one:
//! the values of a group in the order of the input.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let text = |column, row| result.value(column, row).try_to_string().unwrap_or("NULL".into());
    let mut rows: Vec<String> = (0..result.row_count())
        .map(|row| {
            let values: Vec<String> = (0..result.column_count()).map(|column| text(column, row)).collect();
            values.join("|")
        })
        .collect();
    rows.sort();
    rows
}

/// `n` and `s` have NULLs, `w` is too long to be inlined; `skewed` is one group for nine rows in ten.
const TABLE: &str = "SELECT i, CASE WHEN i % 5 > 0 THEN (hash(i) % 90001)::INTEGER END AS n, (i % 2 = 0) AS b, \
     CASE WHEN i % 7 > 0 THEN (hash(i) % 1000)::VARCHAR END AS s, 'a text that is not inlined ' || (hash(i) % 500) AS w, \
     (hash(i) % 100000)::DECIMAL(9, 2) AS m, (hash(i + 7) % 2)::INTEGER AS two, \
     CASE WHEN i % 11 > 0 THEN (hash(i + 9) % 30)::INTEGER END AS few, 'group ' || (hash(i + 3) % 5000) AS many, \
     CASE WHEN hash(i + 5) % 10 = 0 THEN hash(i + 6) % 100 ELSE 0 END AS skewed, i // 100 AS sorted FROM range(300000) r(i)";

fn table(connection: &mut Connection) {
    connection.query("SET threads = 1").unwrap();
    connection.query(&format!("CREATE TABLE t AS {TABLE}")).unwrap();
}

fn check(connection: &mut Connection, sql: &str) {
    connection.query("SET threads = 1").unwrap();
    let one = rows(connection, sql);
    for threads in [2, 8] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        for _ in 0..2 {
            assert!(rows(connection, sql) == one, "{threads} threads: {sql}");
        }
    }
}

/// Each list as its hash, so that a test does not print and compare millions of values.
const ALL: &str = "hash(list(i)), hash(list(n)), hash(list(b)), hash(list(s)), hash(list(w)), hash(list(m)), \
     hash(array_agg({'a': i, 'b': s})), hash(list([i, n])), hash(list(i) FILTER (i % 3 = 1)), list(i) FILTER (i < 0), \
     hash(list(i ORDER BY m)), hash(list(s ORDER BY n DESC NULLS LAST)), \
     hash(string_agg(s, ',')), hash(string_agg(w)), hash(string_agg(s, '')), hash(string_agg(w, '; ' ORDER BY n)), \
     string_agg(s, ',') FILTER (i < 0), count(*), sum(i), avg(n), median(n), first(i), any_value(n), arg_max(i, m)";

#[test]
fn threads_give_what_one_gives() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    table(&mut c);
    for group in ["two", "few", "many", "skewed", "sorted", "few, two", "i % 3 + 0.5"] {
        for list in [
            ALL,
            "hash(list(i))",
            "hash(string_agg(s, ','))",
            "hash(list(i ORDER BY two))",
        ] {
            check(&mut c, &format!("SELECT {group}, {list} FROM t GROUP BY {group}"));
        }
    }
    // a DISTINCT aggregate, and more than one set of groups, stay on one thread
    check(
        &mut c,
        "SELECT few, hash(list(i)), count(DISTINCT n) FROM t GROUP BY few",
    );
    check(
        &mut c,
        "SELECT few, hash(list(DISTINCT n ORDER BY n)) FROM t GROUP BY few",
    );
    check(&mut c, "SELECT few, two, hash(list(i)) FROM t GROUP BY CUBE (few, two)");
}

/// The lists themselves, not only what threads agree on.
#[test]
fn lists_are_in_the_order_of_the_input() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    table(&mut c);
    c.query("SET threads = 8").unwrap();
    for group in ["two", "many", "skewed"] {
        // rows come in the order of `i`, so a list of it is sorted, and has each row of its group
        let sql = format!(
            "SELECT count(*) FILTER (l IS DISTINCT FROM list_sort(l)), sum(len(l)), sum(list_sum(l)) \
             FROM (SELECT list(i) AS l FROM t GROUP BY {group})"
        );
        assert_eq!(rows(&mut c, &sql), ["0|300000|44999850000"], "{group}");
        let sql = format!(
            "SELECT count(*) FROM (SELECT string_agg(i::VARCHAR, ',') AS s, list(i) AS l FROM t GROUP BY {group}) \
             WHERE s IS DISTINCT FROM list_aggregate(l, 'string_agg', ',')"
        );
        assert_eq!(rows(&mut c, &sql), ["0"], "{group}");
    }
}

/// Values of nested types, with NULLs at each level.
const NESTED: &str = "hash(list(CASE WHEN i % 4 > 0 THEN {'a': n, 's': s, 'w': [w, s, NULL]} END)), \
     hash(list({'inner': {'n': n, 'b': b}, 'm': m})), hash(list(CASE WHEN i % 3 > 0 THEN [n, i, NULL][:i % 4] END)), \
     hash(list([{'n': n}, NULL, {'n': i}])), hash(list(CASE WHEN i % 6 > 0 THEN [i, n]::BIGINT[2] END)), \
     hash(list([{'s': s}, NULL]::STRUCT(s VARCHAR)[2])), hash(list(MAP {i: s, -i - 1: w})), \
     hash(list(union_value(k := i)::UNION(k BIGINT, v VARCHAR))), hash(list({'i': i}::VARIANT)), \
     hash(list({'i': i, 's': s}) FILTER (i % 3 = 1)), hash(list({'i': i, 's': s} ORDER BY m, i))";

#[test]
fn lists_of_nested_values() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    table(&mut c);
    for group in ["two", "many", "skewed"] {
        check(&mut c, &format!("SELECT {group}, {NESTED} FROM t GROUP BY {group}"));
    }
    check(&mut c, &format!("SELECT {NESTED} FROM t"));
    check(
        &mut c,
        &format!("SELECT few, {NESTED} FROM t WHERE i % 13 = 2 GROUP BY few"),
    );
    // each value beside what it was made of
    c.query("SET threads = 8").unwrap();
    for group in ["two", "many", "skewed"] {
        let sql = format!(
            "SELECT count(*), count(*) FILTER (x.v.i = x.i AND x.v.s IS NOT DISTINCT FROM x.s AND x.v.l = [x.i, NULL, x.i + 1] \
             AND (x.o IS NULL) = (x.i % 4 = 0) AND coalesce(x.o.i, x.i) = x.i AND x.p = [x.i, -x.i]::BIGINT[2]) \
             FROM (SELECT unnest(list_zip(list({{'i': i, 's': s, 'l': [i, NULL, i + 1]}}), list(i), list(s), \
             list(CASE WHEN i % 4 > 0 THEN {{'i': i}} END), list([i, -i]::BIGINT[2]))) AS z FROM t GROUP BY {group}) q, \
             LATERAL (SELECT z[1] AS v, z[2] AS i, z[3] AS s, z[4] AS o, z[5] AS p) x"
        );
        assert_eq!(rows(&mut c, &sql), ["300000|300000"], "{group}");
    }
    // a window has its lists worked out row by row
    let sql = "SELECT count(*) FROM (SELECT i, list({'i': i, 's': s}) OVER w AS a, list(i) OVER w AS b, list(s) OVER w AS c \
         FROM t WHERE i < 20000 WINDOW w AS (ORDER BY i ROWS BETWEEN 3 PRECEDING AND 1 FOLLOWING)) \
         WHERE list_transform(a, lambda x: x.i) = b AND list_transform(a, lambda x: x.s) IS NOT DISTINCT FROM c";
    assert_eq!(rows(&mut c, sql), ["20000"]);
}

#[test]
fn inputs_of_many_kinds() {
    let path = std::env::temp_dir().join(format!("list_groups_{}.parquet", std::process::id()));
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    table(&mut c);
    c.query("CREATE TABLE part AS SELECT i FROM t WHERE i % 7 < 3").unwrap();
    let file = path.display();
    c.query(&format!("COPY t TO '{file}' (FORMAT parquet, ROW_GROUP_SIZE 20000)"))
        .unwrap();
    for source in [
        "(SELECT * FROM t WHERE i < 0)",
        "(SELECT * FROM t WHERE i % 499 = 5)",
        "(SELECT * FROM t WHERE i > 290000)",
        "(SELECT * FROM t WHERE i > 200000 UNION ALL SELECT * FROM t WHERE i < 200000)",
        "t JOIN part USING (i)",
        "(SELECT * FROM t LIMIT 200000)",
        &format!("'{file}'"),
    ] {
        for group in ["few", "many"] {
            let list = "hash(list(i)), hash(list(w)), hash(string_agg(s, ',')), sum(i), \
                 hash(list({'n': n, 'w': w})), hash(list([s, w]))";
            check(
                &mut c,
                &format!("SELECT {group}, {list} FROM {source} GROUP BY {group}"),
            );
        }
    }
    // the rows of the first group are lists already
    check(
        &mut c,
        "SELECT few, hash(list(l)) FROM (SELECT sorted, any_value(few) AS few, list(i) AS l FROM t GROUP BY sorted \
         ORDER BY sorted LIMIT 1000000) GROUP BY few",
    );
    std::fs::remove_file(path).unwrap();
}

/// The values of the groups take more than the limit: they go to files, and go on from there.
#[test]
fn groups_in_files() {
    let directory = std::env::temp_dir().join(format!("list_groups_{}.tmp", std::process::id()));
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    c.query(&format!("SET temp_directory = '{}'", directory.display()))
        .unwrap();
    c.query("CREATE TABLE t AS SELECT i, (hash(i) % 1000003)::VARCHAR AS s FROM range(3000000) r(i)")
        .unwrap();
    let sums = |groups: &str, list: &str| {
        format!(
            "SELECT count(*), bit_xor(hash(g, a, b)) \
             FROM (SELECT {groups} AS g, {list} FROM t GROUP BY g)"
        )
    };
    let all = [
        // of hundreds of rows each, few of a chunk
        sums("hash(i + 1) % 5000", "list(i) AS a, string_agg(s, ',') AS b"),
        // of about ten rows each
        sums("(hash(i + 1) % 300000)::VARCHAR", "list(s) AS a, sum(i) AS b"),
        // states that are not combined, as that would not give the very same corr
        sums("hash(i + 1) % 5000", "list(i) AS a, corr(i, length(s)) AS b"),
        // the rows that ORDER BY holds back
        sums("hash(i + 1) % 5000", "list(i ORDER BY s) AS a, count(*) AS b"),
        // values of nested types
        sums(
            "hash(i + 1) % 5000",
            "list(CASE WHEN i % 9 > 0 THEN {'i': i, 's': s} END) AS a, list([i, NULL][:i % 3]) AS b",
        ),
    ];
    for sql in all {
        c.query("RESET memory_limit").unwrap();
        c.query("SET threads = 1").unwrap();
        let one = rows(&mut c, &sql);
        for threads in [1, 2, 8] {
            c.query(&format!("SET threads = {threads}")).unwrap();
            for limit in ["200MB", "100MB"] {
                c.query(&format!("SET memory_limit = '{limit}'")).unwrap();
                assert_eq!(rows(&mut c, &sql), one, "{threads} threads, {limit}: {sql}");
            }
            c.query("RESET memory_limit").unwrap();
            assert_eq!(rows(&mut c, &sql), one, "{threads} threads: {sql}");
        }
    }
    drop(c);
    let _ = std::fs::remove_dir_all(directory);
}

/// New groups come all along the input, also after the states of their partition went to files for the second time.
#[test]
fn groups_that_come_late() {
    let directory = std::env::temp_dir().join(format!("list_groups_late_{}.tmp", std::process::id()));
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    c.query(&format!("SET temp_directory = '{}'", directory.display()))
        .unwrap();
    c.query("CREATE TABLE t AS SELECT i, (hash(i) % 1000003)::VARCHAR AS s FROM range(1200000) r(i)")
        .unwrap();
    let all = [
        // short lists, written once
        (30, "list(i) AS a, string_agg(s, ',') AS b"),
        // long ones, written again each time
        (300, "list(s) AS a, string_agg(s, ',') AS b"),
        // states that are not combined
        (300, "list(i) AS a, corr(i, length(s)) AS b"),
        // values of nested types
        (30, "list({'i': i, 's': s}) AS a, count(*) AS b"),
        (300, "list([s, NULL]) AS a, list({'i': i}) AS b"),
        // the rows that ORDER BY holds back
        (30, "list(i ORDER BY s) AS a, count(*) AS b"),
        (
            300,
            "string_agg(s, ',' ORDER BY s, i) AS a, approx_quantile(i, 0.5) AS b",
        ),
    ];
    for (size, list) in all {
        let sql = format!(
            "SELECT count(*), sum(rows), bit_xor(hash(g, a, b)) \
             FROM (SELECT i // {size} AS g, count(*) AS rows, {list} FROM t GROUP BY g)"
        );
        c.query("RESET memory_limit").unwrap();
        c.query("SET debug_force_external = false").unwrap();
        c.query("SET threads = 1").unwrap();
        let one = rows(&mut c, &sql);
        assert!(one[0].starts_with(&format!("{}|1200000|", 1200000 / size)), "{one:?}");
        for (threads, limit) in [(1, "30MB"), (8, "30MB"), (16, "30MB")] {
            c.query(&format!("SET threads = {threads}")).unwrap();
            c.query(&format!("SET memory_limit = '{limit}'")).unwrap();
            for force in [false, true] {
                c.query(&format!("SET debug_force_external = {force}")).unwrap();
                assert_eq!(
                    rows(&mut c, &sql),
                    one,
                    "{threads} threads, {limit}, forced: {force}: {sql}"
                );
            }
        }
    }
    drop(c);
    let _ = std::fs::remove_dir_all(directory);
}
