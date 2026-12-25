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
