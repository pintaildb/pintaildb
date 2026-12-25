//! `l[i]` and `a[i]` over stored and filtered columns, for elements of all kinds.

use pintaildb::{Connection, Database};

fn one(conn: &mut Connection, sql: &str) -> String {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

#[test]
fn elements_by_index() {
    let directory = std::env::temp_dir().join(format!("pintaildb-list-extract-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let db = Database::open(directory.join("lists.db"), false).unwrap();
    let mut conn = db.connect().unwrap();
    // each element is known from its row and its place; more rows than a vector has, NULL rows and NULL elements
    for (element, null_every) in [
        ("(i * 10 + {k})::DOUBLE", 7),
        ("CASE WHEN (i + {k}) % 5 != 0 THEN i * 10 + {k} END", 7),
        ("'text ' || repeat('x', (i % 20)::INTEGER) || {k}", 7),
        ("[i, {k}, NULL]", 7),
        ("[i, {k}]::BIGINT[2]", 1_000_000),
        ("{'a': i, 'b': 'field ' || {k}}", 1_000_000),
    ] {
        let at = |k: usize| element.replace("{k}", &k.to_string());
        let list = format!("[{}, {}, {}]", at(1), at(2), at(3));
        conn.query("DROP TABLE IF EXISTS t").unwrap();
        conn.query(&format!(
            "CREATE TABLE t AS SELECT i, CASE WHEN i % {null_every} != 3 THEN {list} END AS l,
               CASE WHEN i % {null_every} != 3 THEN array_value({}, {}, {}) END AS a,
               CASE i % 6 WHEN 0 THEN NULL WHEN 1 THEN 0 WHEN 2 THEN 3 WHEN 3 THEN -1 WHEN 4 THEN -4 ELSE 4 END AS n
             FROM range(10000) r(i)",
            at(1),
            at(2),
            at(3)
        ))
        .unwrap();
        conn.query("CHECKPOINT").unwrap();
        for filter in ["true", "i % 3 = 1", "i % 1000 = 5"] {
            for column in ["l", "a"] {
                for (index, expected) in [
                    ("1", at(1)),
                    ("3", at(3)),
                    ("-2", at(2)),
                    ("0", "NULL".to_string()),
                    ("4", "NULL".to_string()),
                    ("-4", "NULL".to_string()),
                    ("NULL::BIGINT", "NULL".to_string()),
                    ("n", format!("CASE WHEN n IN (3, -1) THEN {} END", at(3))),
                ] {
                    let sql = format!(
                        "SELECT count(*) FROM t WHERE {filter} AND {column}[{index}] IS DISTINCT FROM
                         CASE WHEN i % {null_every} != 3 THEN {expected} END"
                    );
                    assert_eq!(one(&mut conn, &sql), "0", "{sql} of {element}");
                }
            }
        }
    }
    // an element of an element
    assert_eq!(one(&mut conn, "SELECT max(a[2].a) FROM t"), "9999");
    assert_eq!(one(&mut conn, "SELECT max(l[-1]['b']) FROM t"), "field 3");
    assert_eq!(
        one(&mut conn, "SELECT sum([[i, 1], [i, 2]][2][-1]) FROM t WHERE i < 10"),
        "20"
    );
    assert_eq!(one(&mut conn, "SELECT count(([]::INTEGER[])[i]) FROM t"), "0");
    assert_eq!(
        one(
            &mut conn,
            "SELECT string_agg(['a', NULL, 'c'][i], '' ORDER BY i) FROM t"
        ),
        "ac"
    );
    drop(conn);
    drop(db);
    std::fs::remove_dir_all(&directory).unwrap();
}

/// What DuckDB 2.0.1 gives, by the index of each row (`n`) and by constant ones.
#[test]
fn elements_as_in_duckdb() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    conn.query("CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy')").unwrap();
    conn.query(
        "CREATE TABLE e AS SELECT i, CASE WHEN i % 4 != 2 THEN ['ok', NULL, 'happy']::mood[] END AS m,
           CASE WHEN i % 4 != 2 THEN [[i, NULL], [], [i + 1]] END AS nested,
           CASE WHEN i % 4 != 2 THEN [i, i + 1, NULL]::BIGINT[3] END AS a,
           CASE WHEN i % 5 != 4 THEN 'wörter' END AS s, MAP {'key': i, 'other': NULL} AS mp,
           [1, -1, 0, 4, NULL, 3000000000, -9223372036854775808, 9223372036854775807, 3, -3][i + 1] AS n
         FROM range(10) r(i)",
    )
    .unwrap();
    for (element, filter, expected) in [
        ("m[n]", "true", "ok happy - - - - - - happy ok"),
        ("nested[n]", "true", "[0, NULL] [2] - - - - - - [9] [9, NULL]"),
        ("nested[-1][1]", "true", "1 2 - 4 5 6 - 8 9 10"),
        ("a[n]", "true", "0 - - - - - - - - 9"),
        ("list_extract(a, n)", "true", "0 - - - - - - - - 9"),
        ("list_element(a, n)", "true", "0 - - - - - - - - 9"),
        ("array_extract(a, n)", "true", "0 - - - - - - - - 9"),
        ("(a::BIGINT[])[n]", "true", "0 - - - - - - - - 9"),
        ("a[2]", "i % 3 = 1", "2 5 8"),
        ("[7, NULL, 9][n]", "true", "7 9 - - - - - - 9 7"),
        // the same functions of a text and of a MAP
        ("s[2]", "true", "ö ö ö ö - ö ö ö ö -"),
        ("s[-1]", "true", "r r r r - r r r r -"),
        ("s[99]", "true", "    -     -"),
        ("mp['key']", "true", "0 1 2 3 4 5 6 7 8 9"),
        ("mp['none']", "true", "- - - - - - - - - -"),
    ] {
        let sql = format!("SELECT string_agg(coalesce({element}::VARCHAR, '-'), ' ' ORDER BY i) FROM e WHERE {filter}");
        assert_eq!(one(&mut conn, &sql), expected, "{element}");
    }
}
