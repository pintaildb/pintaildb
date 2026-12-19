//! UNNEST gives out the rows of an input chunk a vector at a time, however many elements its lists have: the lists of
//! one chunk can have millions. The expected rows are worked out from the formulas that fill the lists.

use pintaildb::{Connection, Database, StreamItem};

fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let text = |row, column| {
        result
            .value(row, column)
            .try_to_string()
            .unwrap_or_else(|_| "NULL".into())
    };
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| text(row, column))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

#[test]
fn chunks_are_of_at_most_a_vector() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let mut sizes = Vec::new();
    connection
        .query_stream("SELECT i, unnest(range(3000)) AS u FROM range(10) t(i)", |item| {
            if let StreamItem::Chunk(chunk) = item {
                sizes.push(chunk.len());
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(sizes.iter().sum::<usize>(), 30_000);
    assert!(sizes.iter().all(|&size| size <= 2048), "{sizes:?}");
}

/// Lists of 0 to 6000 elements, beside shorter ones: each row gives as many rows as its longest list has elements, in
/// order, NULL after the end of the others.
#[test]
fn lists_of_different_lengths() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let created = connection
        .query(
            "CREATE TABLE lists AS SELECT i, CASE WHEN i % 5 = 0 THEN NULL ELSE range(i * 1000 % 7000) END AS a, \
             list_transform(range(i % 4), lambda x: {'s': 'element number ' || x, 'i': i}) AS b FROM range(60) t(i)",
        )
        .unwrap();
    assert_eq!(
        created.value(0, 0).try_to_string().unwrap(),
        "60",
        "the rows of the new table"
    );
    let found = rows(
        &mut connection,
        "SELECT i, x, y.s, y.i FROM (SELECT i, unnest(a) AS x, unnest(b) AS y FROM lists)",
    );
    let mut expected = Vec::new();
    for i in 0..60 {
        let a = if i % 5 == 0 { 0 } else { i * 1000 % 7000 };
        let b = i % 4;
        for at in 0..a.max(b) {
            let x = if at < a { at.to_string() } else { "NULL".into() };
            let y = if at < b {
                format!("element number {at}|{i}")
            } else {
                "NULL|NULL".into()
            };
            expected.push(format!("{i}|{x}|{y}"));
        }
    }
    assert!(expected.len() > 100_000);
    assert!(found == expected, "{} rows, {} expected", found.len(), expected.len());
}

#[test]
fn elements_of_each_kind() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let cases: [(&str, &[&str]); 7] = [
        ("SELECT 1, unnest([NULL, NULL])", &["1|NULL", "1|NULL"]),
        ("SELECT 1, unnest(NULL)", &[]),
        ("SELECT 1, unnest([]::INT[])", &[]),
        ("SELECT unnest([NULL, 3]), unnest([])", &["NULL|NULL", "3|NULL"]),
        ("SELECT unnest([1, 2]::INT[2]), unnest(['a'])", &["1|a", "2|NULL"]),
        ("SELECT unnest([[1, 2], NULL, []])", &["[1, 2]", "NULL", "[]"]),
        (
            "SELECT i, unnest(a) FROM (VALUES (1, [1, 2]::INT[2]), (2, NULL), (3, [5, 6])) t(i, a)",
            &["1|1", "1|2", "3|5", "3|6"],
        ),
    ];
    for (sql, expected) in cases {
        assert_eq!(rows(&mut connection, sql), expected, "{sql}");
    }
}

/// DISTINCT beside another aggregate: the values are told apart a few rows at a time, over lists that give more than a
/// chunk, with a FILTER, NULLs, strings of the same start, structs, an ORDER BY of its own and grouping sets.
#[test]
fn distinct_beside_other_aggregates() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection
        .query(
            "CREATE TABLE v AS SELECT i % 3 AS g, CASE WHEN i % 7 = 0 THEN NULL ELSE repeat('x', 40) || i % 500 END AS s, \
             i % 11 AS n FROM (SELECT unnest(range(9000)) AS i)",
        )
        .unwrap();
    // each of the 500 strings is at i, i + 500, ..., so it meets every g, and is not always NULL
    let cases: [(&str, &[&str]); 4] = [
        (
            "SELECT count(*), count(DISTINCT s), count(DISTINCT n) FROM v",
            &["9000|500|11"],
        ),
        (
            "SELECT g, count(*), count(DISTINCT {'s': s, 'g': g}.s), count(DISTINCT s) FILTER (n < 0) FROM v GROUP BY g \
             ORDER BY g",
            &["0|3000|500|0", "1|3000|500|0", "2|3000|500|0"],
        ),
        (
            "SELECT g, count(*), count(DISTINCT s) FROM v GROUP BY GROUPING SETS ((g), ()) ORDER BY g NULLS LAST",
            &["0|3000|500", "1|3000|500", "2|3000|500", "NULL|9000|500"],
        ),
        (
            "SELECT count(*), string_agg(DISTINCT n::VARCHAR, ',' ORDER BY n::VARCHAR), \
             count(DISTINCT {'s': s, 'g': g}) FROM v WHERE s IS NOT NULL",
            &["7714|0,1,10,2,3,4,5,6,7,8,9|1500"],
        ),
    ];
    for (sql, expected) in cases {
        assert_eq!(rows(&mut connection, sql), expected, "{sql}");
    }
}
