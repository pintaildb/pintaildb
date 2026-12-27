//! CASE, `if` and COALESCE that give structs, lists, arrays and maps.

use pintaildb::{Connection, Database};

fn one(conn: &mut Connection, sql: &str) -> String {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

/// The text of each row's result is that of the branch the row takes, over whole tables and what a filter or a join
/// leaves of them.
#[test]
fn nested_results_are_those_of_the_branch() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    // more rows than a vector has, in runs that fill whole vectors and in rows that alternate
    conn.query(
        "CREATE TABLE t AS SELECT i, CASE WHEN i < 5000 THEN i % 3 ELSE i // 3000 END AS k,
           CASE WHEN i % 11 != 0 THEN range(i % 5) END AS l, ['text number ' || i, NULL] AS s,
           {'a': i, 'b': [i, NULL], 'c': 'a text that is not inlined ' || i} AS x,
           [i, i + 1]::BIGINT[2] AS a, MAP {'k' || i: i} AS m, [{'p': i, 'q': 'q' || i}] AS xs
         FROM range(14000) r(i)",
    )
    .unwrap();
    for (column, other) in [
        ("l", "[i, -1]"),
        ("l", "[]"),
        ("s", "['other']"),
        ("x", "{'a': -i, 'b': [], 'c': NULL}"),
        ("a", "[-i, NULL]::BIGINT[2]"),
        ("m", "MAP {'other': -i}"),
        ("xs", "[{'p': -i, 'q': NULL}, NULL]"),
    ] {
        for rows in [
            "t",
            "t WHERE i % 7 = 2",
            "t JOIN range(0, 20000, 4) r(j) ON t.i = r.j // 8",
        ] {
            for (result, text) in [
                (
                    format!("CASE WHEN k = 0 THEN {column} WHEN k = 1 THEN {other} END"),
                    format!("CASE WHEN k = 0 THEN {column}::VARCHAR WHEN k = 1 THEN ({other})::VARCHAR END"),
                ),
                (
                    format!("CASE WHEN k = 0 THEN NULL WHEN k = 1 THEN {other} ELSE {column} END"),
                    format!("CASE WHEN k = 0 THEN NULL WHEN k = 1 THEN ({other})::VARCHAR ELSE {column}::VARCHAR END"),
                ),
                (
                    format!("coalesce(if(k = 0, {column}, NULL), if(k = 1, {other}, NULL), {column})"),
                    format!(
                        "coalesce(if(k = 0, {column}::VARCHAR, NULL), if(k = 1, ({other})::VARCHAR, NULL),
                           {column}::VARCHAR)"
                    ),
                ),
            ] {
                let sql = format!(
                    "SELECT count(*) FROM (SELECT {result} AS y, {text} AS z FROM {rows})
                             WHERE y::VARCHAR IS DISTINCT FROM z"
                );
                assert_eq!(one(&mut conn, &sql), "0", "{sql}");
            }
        }
    }
    // fields and elements of NULL results are NULL
    let sql = "SELECT count(y.a), count(y.b), count(z[1]), sum(len(w)) FROM (SELECT if(k = 0, x, NULL) AS y,
               if(k = 0, a, NULL) AS z, if(k = 0, s, NULL) AS w FROM t)";
    let rows = one(&mut conn, "SELECT count(*) FROM t WHERE k = 0");
    let result = conn.query(sql).unwrap();
    for column in 0..3 {
        assert_eq!(result.try_value(column, 0).unwrap().try_to_string().unwrap(), rows);
    }
}
