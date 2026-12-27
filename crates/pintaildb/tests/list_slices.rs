//! `l[a:b]` over stored and filtered columns, and what reads the lists it gives.

use pintaildb::{Connection, Database};

fn one(conn: &mut Connection, sql: &str) -> String {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

/// Each slice is a list made of the elements in it, for elements of all kinds.
#[test]
fn slices_of_stored_lists() {
    let directory = std::env::temp_dir().join(format!("pintaildb-list-slices-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let db = Database::open(directory.join("lists.db"), false).unwrap();
    let mut conn = db.connect().unwrap();
    for element in [
        "(i * 10 + {k})::DOUBLE",
        "CASE WHEN (i + {k}) % 5 != 0 THEN i * 10 + {k} END",
        "'text ' || repeat('x', (i % 20)::INTEGER) || {k}",
        "[i, {k}, NULL]",
        "[i, {k}]::BIGINT[2]",
        "{'a': i, 'b': 'field ' || {k}}",
    ] {
        let list = |ks: &[usize]| {
            let items: Vec<String> = ks.iter().map(|k| element.replace("{k}", &k.to_string())).collect();
            format!("[{}]", items.join(", "))
        };
        let all = list(&[1, 2, 3, 4, 5]);
        conn.query("DROP TABLE IF EXISTS t").unwrap();
        let of = format!("SELECT typeof({}) FROM range(1) r(i)", element.replace("{k}", "1"));
        let ty = one(&mut conn, &of);
        conn.query(&format!(
            "CREATE TABLE t AS SELECT i, CASE WHEN i % 7 != 3 THEN {all} END AS l, {all}::{ty}[5] AS a,
               [NULL, 1, 2][i % 3 + 1] AS n FROM range(10000) r(i)"
        ))
        .unwrap();
        conn.query("CHECKPOINT").unwrap();
        for filter in ["true", "i % 3 = 1", "i % 1000 = 5"] {
            for (column, null) in [("l", "i % 7 = 3"), ("a", "false")] {
                for (slice, expected) in [
                    ("1:3", list(&[1, 2, 3])),
                    ("2:2", list(&[2])),
                    ("-2:", list(&[4, 5])),
                    (":-4", list(&[1, 2])),
                    ("0:99", all.clone()),
                    ("5:-:-2", list(&[5, 3, 1])),
                    ("2:5:2", list(&[2, 4])),
                    (
                        "n:3",
                        format!(
                            "CASE n WHEN 1 THEN {} WHEN 2 THEN {} END",
                            list(&[1, 2, 3]),
                            list(&[2, 3])
                        ),
                    ),
                ] {
                    let sql = format!(
                        "SELECT count(*) FROM t WHERE {filter} AND {column}[{slice}] IS DISTINCT FROM
                         CASE WHEN NOT ({null}) THEN {expected} END"
                    );
                    assert_eq!(one(&mut conn, &sql), "0", "{sql} of {element}");
                }
                let sql = format!("SELECT count(*) FROM t WHERE {filter} AND len({column}[4:2]) != 0");
                assert_eq!(one(&mut conn, &sql), "0", "{sql} of {element}");
            }
        }
    }
    drop((conn, db));
    std::fs::remove_dir_all(&directory).ok();
}

/// What takes the elements of a list has only those of the slice: groups, casts, lambdas, UNNEST, aggregates, slices of
/// slices, and tables written from them.
#[test]
fn slices_are_used_as_lists() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    // elements outside of the slice are no numbers, and would make a cast fail
    conn.query("CREATE TABLE t AS SELECT i, ['x', i::VARCHAR, (i % 3)::VARCHAR, '7', 'y'] AS l FROM range(5000) r(i)")
        .unwrap();
    for (sql, expected) in [
        ("SELECT sum(list_sum(l[2:4]::BIGINT[])) FROM t", "12537499"),
        ("SELECT sum(list_sum(l[3:4]::BIGINT[])) FROM t", "39999"),
        (
            "SELECT sum(list_sum(list_transform(l[2:4], lambda x: x::BIGINT))) FROM t",
            "12537499",
        ),
        (
            "SELECT sum(list_sum(list_transform(l[4:4], lambda x: x::BIGINT))) FROM t",
            "35000",
        ),
        (
            "SELECT sum(x::BIGINT) FROM (SELECT unnest(l[2:4]) AS x FROM t)",
            "12537499",
        ),
        (
            "SELECT count(*) FROM (SELECT l[3:4] AS k, count(*) FROM t GROUP BY k)",
            "3",
        ),
        ("SELECT count(*) FROM (SELECT DISTINCT l[4:] FROM t)", "1"),
        ("SELECT l[3:5] FROM t ORDER BY l[3:5] DESC, i LIMIT 1", "[2, 7, y]"),
        ("SELECT sum(l[2:4][-2:][1]::BIGINT) FROM t", "4999"),
        ("SELECT max(array_to_string(l[3:4] || l[5:5], '-')) FROM t", "2-7-y"),
        ("SELECT count(*) FROM t a JOIN t b ON a.l[2:3] = b.l[2:3]", "5000"),
    ] {
        assert_eq!(one(&mut conn, sql), expected, "{sql}");
    }
    conn.query("CREATE TABLE s AS SELECT i, l[2:3] AS few, l[1:4] AS most FROM t")
        .unwrap();
    let sql = "SELECT count(*) FROM s WHERE few = [i::VARCHAR, (i % 3)::VARCHAR]
               AND most = ['x', i::VARCHAR, (i % 3)::VARCHAR, '7']";
    assert_eq!(one(&mut conn, sql), "5000");
}
