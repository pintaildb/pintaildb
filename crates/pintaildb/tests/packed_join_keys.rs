//! A hash join on several integer columns, null-safe ones too, packs each row's values into 128 bits for its key. Its
//! results are those of the same join on the values as HUGEINTs, whose keys are encoded as bytes: of every join type,
//! with NULLs, negative values and values that differ only in their high bits, on one thread and on several.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut rows: Vec<Vec<String>> = (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| {
                    result
                        .value(column, row)
                        .try_to_string()
                        .unwrap_or_else(|_| "NULL".into())
                })
                .collect()
        })
        .collect();
    rows.sort();
    rows
}

#[test]
fn packed_join_keys_join_as_encoded_keys_do() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // `a` small and signed, `b` large (values apart only above 32 bits), `c` a SMALLINT, `d` a UTINYINT; a NULL in
    // each now and then; the
    // left's `a` goes past the right's, so that some left rows match nothing
    for (name, rows_of, seed, spread) in [("l", 3000, 7, 9), ("r", 500, 11, 7)] {
        rows(
            &mut connection,
            &format!(
                "CREATE TABLE {name} AS SELECT i AS id, \
                   CASE WHEN (i * {seed}) % 13 = 0 THEN NULL ELSE ((i * {seed}) % {spread} - 3)::INTEGER END AS a, \
                   CASE WHEN (i * {seed}) % 17 = 0 THEN NULL ELSE ((i * {seed}) % 3)::BIGINT << 40 END AS b, \
                   CASE WHEN (i * {seed}) % 19 = 0 THEN NULL ELSE ((i * {seed}) % 5 - 2)::SMALLINT END AS c, \
                   CASE WHEN (i * {seed}) % 23 = 0 THEN NULL ELSE ((i * {seed}) % 4)::UTINYINT END AS d, \
                   CASE WHEN (i * {seed}) % 29 = 0 THEN NULL ELSE -((i * {seed}) % 2)::BIGINT * 3000000000 END AS e \
                 FROM range({rows_of}) t(i)"
            ),
        );
    }
    // the keys of each join: as they are (packed), and as HUGEINTs (encoded)
    let conditions = [
        // three INTEGER-sized columns, null-safe: 33 + 65 + 17 bits
        [
            "a IS NOT DISTINCT FROM",
            "b IS NOT DISTINCT FROM",
            "c IS NOT DISTINCT FROM",
        ]
        .as_slice(),
        // not null-safe, where a NULL never matches
        ["a =", "c =", "d ="].as_slice(),
        // mixed
        ["a =", "b IS NOT DISTINCT FROM", "d IS NOT DISTINCT FROM"].as_slice(),
        // two BIGINTs and two more, null-safe: 65 + 65 + 33 + 17 bits, past 128
        [
            "b IS NOT DISTINCT FROM",
            "e IS NOT DISTINCT FROM",
            "a IS NOT DISTINCT FROM",
            "c IS NOT DISTINCT FROM",
        ]
        .as_slice(),
        // one null-safe column
        ["c IS NOT DISTINCT FROM"].as_slice(),
    ];
    for threads in [1, 8] {
        rows(&mut connection, &format!("SET threads = {threads}"));
        for condition in conditions {
            let on = |hugeint: bool| {
                condition
                    .iter()
                    .map(|part| {
                        let (column, op) = part.split_once(' ').unwrap();
                        if hugeint {
                            format!("l.{column}::HUGEINT {op} r.{column}::HUGEINT")
                        } else {
                            format!("l.{column} {op} r.{column}")
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" AND ")
            };
            for join in ["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN", "SEMI JOIN", "ANTI JOIN"] {
                let select = if join.starts_with("SEMI") || join.starts_with("ANTI") {
                    "l.id"
                } else {
                    "l.id, r.id"
                };
                let query = |hugeint: bool| format!("SELECT {select} FROM l {join} r ON {}", on(hugeint));
                let packed = rows(&mut connection, &query(false));
                // (an ANTI join of `c` alone is empty: each of its values is on both sides)
                assert!(join.starts_with("ANTI") || !packed.is_empty(), "{}", query(false));
                assert_eq!(
                    packed,
                    rows(&mut connection, &query(true)),
                    "{threads} threads: {}",
                    query(false)
                );
            }
            // a MARK join, of IN with a row of values
            let columns: Vec<&str> = condition.iter().map(|part| part.split_once(' ').unwrap().0).collect();
            if condition.iter().all(|part| part.ends_with('=')) && columns.len() > 1 {
                let list = columns.join(", ");
                let hugeints = columns
                    .iter()
                    .map(|column| format!("{column}::HUGEINT"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let packed = format!("SELECT id, ({list}) IN (SELECT {list} FROM r) FROM l");
                let encoded = format!("SELECT id, ({hugeints}) IN (SELECT {hugeints} FROM r) FROM l");
                assert_eq!(
                    rows(&mut connection, &packed),
                    rows(&mut connection, &encoded),
                    "{threads} threads: {packed}"
                );
            }
        }
    }
}
