//! ARRAY values where a LIST is expected: `len` and the list functions give what they give for the same LIST.

use pintaildb::{Connection, Database};

fn one(conn: &mut Connection, sql: &str) -> String {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

/// Compares, over `table` with an ARRAY `a` of `ty` and the same values as a LIST `l`, what is done with both.
fn compare(conn: &mut Connection, table: &str, ty: &str) {
    let calls = [
        "len(@)",
        "length(@)",
        "array_length(@)",
        "@::ELEMENT[]",
        "list_reverse(@)",
        "list_sort(@)",
        "list_aggregate(@, 'count')",
        "list_aggregate(@, 'max')",
        "len(list_distinct(@))",
        "list_contains(@, @[2])",
        "list_concat(@, @)",
        "list_transform(@, lambda x: x IS NULL)",
        "@[2:3]",
        "hash(@::ELEMENT[])",
        // casts that change the elements too
        "@::VARCHAR[]",
        "TRY_CAST(@::VARCHAR[] AS INTEGER[])",
    ];
    // all rows, those a filter leaves, and a part of them that starts within a vector
    let rows = [
        table.to_string(),
        format!("{table} WHERE i % 3 = 1"),
        format!("(SELECT * FROM {table} LIMIT 900 OFFSET 1501)"),
    ];
    for call in calls {
        let call = call.replace("ELEMENT", ty);
        let (array, list) = (call.replace('@', "a"), call.replace('@', "l"));
        for rows in &rows {
            let sql = format!(
                "SELECT count(*) FROM (SELECT {array} AS x, {list} AS y FROM {rows}) WHERE x IS DISTINCT FROM y"
            );
            assert_eq!(one(conn, &sql), "0", "{sql}");
        }
    }
    // NULL rows leave no elements behind
    for what in [
        "count(DISTINCT @::ELEMENT[]) FROM ROWS",
        "max(@::ELEMENT[]) FROM ROWS",
        "(count(*), bit_xor(hash(i)), bit_xor(hash(e))) FROM (SELECT i, unnest(@::ELEMENT[]) AS e FROM ROWS)",
    ] {
        for rows in &rows {
            let sql = |column| {
                let sql = what.replace('@', column).replace("ELEMENT", ty).replace("ROWS", rows);
                format!("SELECT {sql}")
            };
            assert_eq!(one(conn, &sql("a")), one(conn, &sql("l")), "{}", sql("a"));
        }
    }
    // a join on the values, where NULLs meet nothing, or each other
    for condition in ["x.@ = y.l", "x.@ IS NOT DISTINCT FROM y.l"] {
        let sql = |column: &str| {
            let on = condition.replace('@', column).replace("x.a", &format!("x.a::{ty}[]"));
            format!(
                "SELECT (count(*), sum(x.i), sum(y.i)) FROM {table} x JOIN {table} y ON x.i < 200 AND y.i < 200 AND {on}"
            )
        };
        assert_eq!(one(conn, &sql("a")), one(conn, &sql("l")), "{}", sql("a"));
    }
    // rows of a join, whose arrays are read through a selection
    let sql = format!(
        "SELECT count(*) FROM {table} t JOIN range(0, 15000, 3) r(j) ON t.i = r.j // 6
         WHERE a::{ty}[] IS DISTINCT FROM l OR len(a) IS DISTINCT FROM len(l)"
    );
    assert_eq!(one(conn, &sql), "0", "{sql}");
}

/// [`compare`] of arrays of three of `element`, an expression of `ty` over the row `i` and the place `@` in the array:
/// computed, read from a database file and read from Parquet.
fn list_functions_read_arrays_of(name: &str, element: &str, ty: &str) {
    let directory = std::env::temp_dir().join(format!("pintail-array-as-list-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    let elements = ["1", "2", "3"].map(|k| element.replace('@', k)).join(", ");
    // more rows than a vector has; every eleventh is NULL
    conn.query(&format!(
        "CREATE TABLE t AS SELECT i,
           CASE WHEN i % 11 != 0 THEN array_value({elements}) END::{ty}[3] AS a,
           CASE WHEN i % 11 != 0 THEN [{elements}] END::{ty}[] AS l
         FROM range(2500) r(i)"
    ))
    .unwrap();
    assert_eq!(one(&mut conn, "SELECT count(a) FROM t"), "2272");
    compare(&mut conn, "t", ty);
    // from a file, where the column is read rather than computed
    let file = directory.join("arrays.db").display().to_string();
    conn.query(&format!("ATTACH '{file}' AS f")).unwrap();
    conn.query("CREATE TABLE f.stored AS FROM t").unwrap();
    conn.query("CHECKPOINT f").unwrap();
    compare(&mut conn, "f.stored", ty);
    // Parquet has only lists
    let parquet = directory.join("arrays.parquet").display().to_string();
    conn.query(&format!("COPY t TO '{parquet}'")).unwrap();
    conn.query(&format!(
        "CREATE TEMP VIEW p AS SELECT i, a::{ty}[3] AS a, l::{ty}[] AS l FROM read_parquet('{parquet}')"
    ))
    .unwrap();
    compare(&mut conn, "p", ty);
    drop(conn);
    std::fs::remove_dir_all(&directory).ok();
}

#[test]
fn list_functions_read_arrays_of_doubles() {
    list_functions_read_arrays_of("doubles", "CASE WHEN i % 7 != 0 THEN (i + @) / 2 END", "DOUBLE");
}

#[test]
fn list_functions_read_arrays_of_texts() {
    let element = "CASE WHEN (i + @) % 5 != 0 THEN 'text ' || repeat('x', ((i + @) % 20)::INTEGER) END";
    list_functions_read_arrays_of("texts", element, "VARCHAR");
}

#[test]
fn list_functions_read_arrays_of_lists() {
    list_functions_read_arrays_of("lists", "[i, NULL, @]", "BIGINT[]");
}

#[test]
fn list_functions_read_arrays_of_arrays() {
    list_functions_read_arrays_of("arrays", "array_value(i, @)", "BIGINT[2]");
}

#[test]
fn list_functions_read_arrays_of_structs() {
    let element = "{'x': i, 'y': 'field ' || @}";
    list_functions_read_arrays_of("structs", element, "STRUCT(x BIGINT, y VARCHAR)");
}

/// `len` of an ARRAY does not look at the elements, but they are still computed.
#[test]
fn len_evaluates_its_argument() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    assert_eq!(one(&mut conn, "SELECT len(array_value(1, NULL, 3))"), "3");
    assert_eq!(one(&mut conn, "SELECT len(NULL::INTEGER[3]) IS NULL"), "true");
    assert_eq!(one(&mut conn, "SELECT typeof(len(array_value(1, 2)))"), "BIGINT");
    conn.query("CREATE SEQUENCE s").unwrap();
    assert_eq!(
        one(
            &mut conn,
            "SELECT sum(len(array_value(nextval('s'), i))) FROM range(100) r(i)"
        ),
        "200"
    );
    assert_eq!(one(&mut conn, "SELECT nextval('s')"), "101");
    let error = conn
        .query("SELECT sum(len(array_value(('x' || i)::INTEGER, 1))) FROM range(10) r(i)")
        .expect_err("a text that is no number");
    assert!(error.to_string().contains("Could not convert string"), "{error}");
}

/// Lists cast to an ARRAY: the elements, NULLs, and what a list of another length gives.
#[test]
fn lists_cast_to_arrays() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    conn.query(
        "CREATE TABLE t AS SELECT i, CASE WHEN i % 11 != 0 THEN [i, CASE WHEN i % 7 != 0 THEN i * 2 END] END AS l,
           range(i % 4) AS r FROM range(5000) x(i)",
    )
    .unwrap();
    // all rows, and those a filter leaves
    for rows in ["t", "t WHERE i % 3 = 1"] {
        for ty in ["BIGINT", "INTEGER", "DOUBLE", "VARCHAR"] {
            let sql = format!(
                "SELECT count(*) FROM (SELECT *, l::{ty}[2] AS a FROM {rows}) WHERE (a IS NULL) != (l IS NULL)
                 OR a[1] IS DISTINCT FROM l[1]::{ty} OR a[2] IS DISTINCT FROM l[2]::{ty}"
            );
            assert_eq!(one(&mut conn, &sql), "0", "{sql}");
        }
    }
    let sql = "SELECT count(*) FROM (SELECT r, TRY_CAST(r AS INTEGER[2]) AS a FROM t)
               WHERE (a IS NOT NULL) != (len(r) = 2) OR a::BIGINT[] != r";
    assert_eq!(one(&mut conn, sql), "0");
    // rows with a list of another length are fine where a filter leaves them out
    let sql = "SELECT count(r::INTEGER[2]) FROM t WHERE len(r) = 2";
    assert_eq!(one(&mut conn, sql), "1250");
    let error = conn
        .query("SELECT r::INTEGER[2] FROM t WHERE i >= 3")
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("Cannot cast list with length 3 to array with length 2"),
        "{error}"
    );
}
