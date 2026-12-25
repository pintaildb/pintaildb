//! `list_sum` and the other aggregates of lists, `list_contains` and `list_position` over tables: what `unnest` and the
//! aggregates give.

use pintaildb::{Connection, Database};

fn one(conn: &mut Connection, sql: &str) -> String {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

#[test]
fn lists_like_their_elements() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    // more rows than a vector has, with NULL lists, empty ones and NULL elements
    conn.query(
        "CREATE TABLE t AS SELECT i, CASE WHEN i % 11 != 0 THEN
             list_transform(range(i % 6), lambda k: CASE WHEN (i + k) % 5 != 0 THEN (i * 7 + k * 3) % 40 END) END AS n
         FROM range(10000) r(i)",
    )
    .unwrap();
    conn.query(
        "CREATE TABLE lists AS SELECT i, n, n::DOUBLE[] AS d, n::DECIMAL(6, 2)[] AS m,
             list_transform(n, lambda x: 'text that is not inlined ' || x) AS s FROM t",
    )
    .unwrap();
    for column in ["n", "d", "m", "s"] {
        for aggregate in ["sum", "avg", "min", "max", "count", "median", "string_agg", "bit_xor"] {
            if (column == "s" && matches!(aggregate, "sum" | "avg" | "median"))
                || (column != "n" && aggregate == "bit_xor")
            {
                continue;
            }
            for filter in ["true", "i % 3 = 1"] {
                let wrong = one(
                    &mut conn,
                    &format!(
                        "SELECT count(*) FROM (SELECT i, list_{aggregate}({column}) AS a FROM lists WHERE {filter}) l
                         JOIN (SELECT i, {aggregate}(x) AS b FROM (SELECT i, unnest({column}) AS x FROM lists)
                               GROUP BY i) u USING (i) WHERE a IS DISTINCT FROM b"
                    ),
                );
                assert_eq!(wrong, "0", "{aggregate} of {column} where {filter}");
            }
        }
        let wrong = one(
            &mut conn,
            &format!(
                "SELECT count(*) FROM (SELECT list_position({column}, {column}[3]) AS p, list_contains({column}, {column}[3])
                     AS c, {column} AS l FROM lists)
                 WHERE CASE WHEN l[3] IS NULL THEN c AND l[3] IS NULL
                     ELSE NOT c OR p > 3 OR l[p] != l[3] OR (p > 1 AND l[1] = l[3]) END"
            ),
        );
        assert_eq!(wrong, "0", "searches of {column}");
    }
}

#[test]
fn constants_nulls_and_collations() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    for (sql, expected) in [
        ("sum(list_position([5, 3, 1], i::INTEGER))", "6"),
        ("count(list_contains([5, NULL], NULL::INTEGER))", "0"),
        ("bool_or(list_contains([], i))", "false"),
        ("min(list_position([5, NULL], NULL::INTEGER))", "2"),
        ("count(list_sum(NULL::INTEGER[]))", "0"),
        ("min(list_count([NULL, 1]))", "1"),
        ("max(list_max(['b' COLLATE NOCASE, 'C', 'a']))", "C"),
        ("max(list_min(['b' COLLATE NOCASE, 'A', 'a']))", "A"),
        // these leave 0 if they are added one after another in doubles
        ("max(list_sum([1e16, i, -1e16]))", "5.0"),
        ("max(list_aggregate([i, 1, 3], 'quantile_cont', 0.5))", "3.0"),
    ] {
        assert_eq!(
            one(&mut conn, &format!("SELECT {sql} FROM range(6) r(i)")),
            expected,
            "{sql}"
        );
    }
}

/// Types that say more than their id: enums, named types, JSON, structs of them, and texts with a collation; from a
/// table, and from views, whose functions are bound again once the file is opened again.
#[test]
fn named_types_and_views() {
    let folder = std::env::temp_dir().join(format!("pintaildb-list-aggregates-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("lists.db");
    let path = path.to_str().unwrap();
    let columns = ["e", "x", "j", "m", "s", "c", "v"];
    let aggregates = ["min", "max", "first", "last", "any_value", "mode", "count"];
    let wrong = |conn: &mut Connection, column: &str, aggregate: &str| {
        let expected =
            format!("(SELECT i, {aggregate}(x) AS b FROM (SELECT i, unnest({column}) AS x FROM t) GROUP BY i)");
        for lists in [
            format!("(SELECT i, list_{aggregate}({column}) AS a FROM t)"),
            format!("(SELECT i, a FROM {aggregate}_{column})"),
        ] {
            let sql = format!(
                "SELECT count(*) || ' ' || count(*) FILTER (WHERE a::VARCHAR IS DISTINCT FROM b::VARCHAR)
                 FROM {lists} JOIN {expected} USING (i)"
            );
            assert_eq!(one(conn, &sql), "3000 0", "{aggregate} of {column} from {lists}");
        }
    };
    {
        let mut conn = Database::open(path, false).unwrap().connect().unwrap();
        for sql in [
            "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy')",
            "CREATE TYPE number AS INTEGER",
            "CREATE TABLE t AS SELECT i,
                 [NULL, ['ok', 'sad', 'happy'][1 + i % 3], ['ok', 'sad', 'happy'][1 + i % 2]]::mood[] AS e,
                 [i % 10, NULL, 5, i % 10]::number[] AS x,
                 ['{\"a\": ' || i || '}', '[1]', '[1]']::JSON[] AS j,
                 [i / 100, 7.25, 7.25]::DECIMAL(7, 2)[] AS m,
                 [{'k': 'ok'::mood, 'n': (i % 4)::number}, {'k': 'sad'::mood, 'n': 2::number}] AS s,
                 ['b', 'C' || i % 3, 'a', 'a'] AS c,
                 ['b' COLLATE NOCASE, 'C' || i % 3, 'a', 'a'] AS v
             FROM range(3000) r(i)",
            "CREATE VIEW sums AS SELECT i, list_sum(m) AS a, list_avg(m) AS b, list_sum(x) AS c FROM t",
        ] {
            conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        for column in columns {
            for aggregate in aggregates {
                let view =
                    format!("CREATE VIEW {aggregate}_{column} AS SELECT i, list_{aggregate}({column}) AS a FROM t");
                conn.query(&view).unwrap_or_else(|e| panic!("{view}: {e}"));
                wrong(&mut conn, column, aggregate);
            }
        }
        // the collation of the texts that say none
        conn.query("SET default_collation = 'nocase'").unwrap();
        for aggregate in ["min", "max", "first", "mode"] {
            wrong(&mut conn, "c", aggregate);
        }
        assert_eq!(one(&mut conn, "SELECT max(list_max(c)) FROM t"), "C2");
    }
    let mut conn = Database::open(path, false).unwrap().connect().unwrap();
    for column in columns {
        for aggregate in aggregates {
            wrong(&mut conn, column, aggregate);
        }
    }
    // (each on its own: next to a `sum`, an `avg` is made from that sum, which can change its last digit)
    for (result, aggregate, column) in [("a", "sum", "m"), ("b", "avg", "m"), ("c", "sum", "x")] {
        let sql = format!(
            "SELECT count(*) || ' ' || count(*) FILTER (WHERE {result} IS DISTINCT FROM expected)
             FROM sums JOIN (SELECT i, {aggregate}(y) AS expected FROM (SELECT i, unnest({column}) AS y FROM t)
                             GROUP BY i) USING (i)"
        );
        assert_eq!(one(&mut conn, &sql), "3000 0", "{aggregate} of {column}");
    }
    drop(conn);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Rows that all have one long list, with a constant and with a needle each.
#[test]
fn rows_that_share_a_long_list() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    conn.query("CREATE TABLE long AS SELECT range(50000) AS l").unwrap();
    for (sql, expected) in [
        ("SELECT sum(list_sum(l)) FROM long, range(300)", "374992500000"),
        ("SELECT sum(list_position(l, i)) FROM long, range(300) r(i)", "45150"),
        (
            "SELECT count(*) FILTER (WHERE list_contains(l, i)) FROM long, range(49900, 50100) r(i)",
            "100",
        ),
    ] {
        assert_eq!(one(&mut conn, sql), expected, "{sql}");
    }
}
