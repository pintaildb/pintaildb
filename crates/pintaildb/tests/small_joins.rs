//! Joins with small tables of unique integer keys, and what is computed and grouped from their columns, must give what
//! the same queries give in a form that takes none of the shortcuts for them.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap_or("NULL".into()))
                .collect()
        })
        .collect()
}

#[test]
fn unique_keys_of_every_integer_type() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    for (ty, first) in [
        ("TINYINT", "-128"),
        ("SMALLINT", "-32768"),
        ("INTEGER", "-2147483648"),
        ("BIGINT", "-9223372036854775808"),
        ("UTINYINT", "156"),
        ("USMALLINT", "65436"),
        ("UINTEGER", "4294967196"),
        ("UBIGINT", "18446744073709551516"),
        ("DATE", "'2024-02-01'"),
    ] {
        // a type's least or greatest values; the facts have NULLs and keys that the other side does not have
        let key = |i: &str| match ty {
            "DATE" => format!("(DATE {first} + ({i})::INTEGER)"),
            _ => format!("({first}::HUGEINT + {i})::{ty}"),
        };
        rows(&mut connection, "DROP TABLE IF EXISTS facts");
        rows(&mut connection, "DROP TABLE IF EXISTS small");
        for sql in [
            format!(
                "CREATE TABLE facts AS SELECT i, CASE WHEN i % 23 = 0 THEN NULL ELSE {} END AS k FROM range(30000) r(i)",
                key("i * 7919 % 100")
            ),
            format!(
                "CREATE TABLE small AS SELECT {} AS k, 'name ' || i AS name, i AS n FROM range(100) r(i) WHERE i % 9 <> 4 \
                 UNION ALL SELECT NULL, 'none', -1",
                key("i")
            ),
        ] {
            rows(&mut connection, &sql);
        }
        for threads in [1, 4] {
            rows(&mut connection, &format!("SET threads = {threads}"));
            let select = |condition: &str| {
                format!(
                    "SELECT count(*), sum(i), sum(n), sum(i * n), min(name), max(name), count(DISTINCT name), \
                     bit_xor(hash(i, name)) FROM facts JOIN small ON facts.k = small.k {condition}"
                )
            };
            let joined = rows(&mut connection, &select(""));
            assert_ne!(joined[0][0], "0", "{ty}");
            assert_eq!(
                joined,
                rows(&mut connection, &select("AND i + n >= 0")),
                "{ty} {threads}"
            );
        }
        // a key that is there twice gives both of its rows
        let count = "SELECT count(*) FROM facts JOIN small USING (k)";
        let before: i64 = rows(&mut connection, count)[0][0].parse().unwrap();
        let of_one = format!("SELECT count(*) FROM facts WHERE k = {}", key("1"));
        let of_one: i64 = rows(&mut connection, &of_one)[0][0].parse().unwrap();
        rows(
            &mut connection,
            &format!("INSERT INTO small VALUES ({}, 'twice', 5)", key("1")),
        );
        assert!(of_one > 0);
        assert_eq!(
            rows(&mut connection, count)[0][0],
            (before + of_one).to_string(),
            "{ty}"
        );
    }
}

#[test]
fn groups_and_functions_of_several_small_tables() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    for sql in [
        "CREATE TABLE facts AS SELECT i, (i * 31 % 7)::INTEGER AS a, (i * 7919 % 23)::INTEGER AS b, \
         (i * 101 % 1500)::INTEGER AS c, i % 13 AS n FROM range(120000) r(i)",
        "CREATE TABLE ta AS SELECT i::INTEGER AS a, CASE WHEN i = 3 THEN NULL ELSE 'Warehouse number ' || (i // 2) END AS an \
         FROM range(6) r(i)",
        "CREATE TABLE tb AS SELECT i::INTEGER AS b, ['x', 'yy', NULL, 'a long enough string'][i % 4 + 1] AS bn, \
         i % 3 AS bi FROM range(23) r(i)",
        "CREATE TABLE tc AS SELECT i::INTEGER AS c, 'c' || (i % 40) AS cn, i::VARCHAR AS digits FROM range(1400) r(i)",
    ] {
        rows(&mut connection, sql);
    }
    let from = "FROM facts JOIN ta USING (a) JOIN tb USING (b) JOIN tc USING (c)";
    let groups: &[&[&str]] = &[
        &["an", "bn"],
        &["an", "bn", "bi"],
        &["bi", "an", "bn"],
        // more combinations than there are ids for
        &["an", "bn", "cn"],
        &["substring({an}, 1, 11)", "bn"],
        &["substring({an}, 11, 3)", "substring({an}, 1, 3)", "upper({bn})"],
        &["length({bn})", "concat({an}, '-')", "replace({bn}, 'y', 'z')"],
        &["left({cn}, 2)", "right({cn}, 1)", "contains({cn}, '1')"],
        &["coalesce({bn}, 'none')", "{bn} IS NULL", "{an} LIKE '%1'"],
    ];
    for threads in [1, 4] {
        rows(&mut connection, &format!("SET threads = {threads}"));
        for groups in groups {
            // a column through a CASE of the facts is no longer one of the joined rows
            let select = |plain: bool| {
                let mut list = Vec::new();
                for group in *groups {
                    let mut group = if group.contains('{') {
                        group.to_string()
                    } else {
                        format!("{{{group}}}")
                    };
                    for name in ["an", "bn", "cn", "bi"] {
                        let made = format!("(CASE WHEN i >= 0 THEN {name} END)");
                        group = group.replace(&format!("{{{name}}}"), if plain { name } else { &made });
                    }
                    list.push(group);
                }
                format!(
                    "SELECT {}, count(*), sum(n), min(i), max(i) {from} GROUP BY ALL ORDER BY ALL",
                    list.join(", ")
                )
            };
            let (plain, made) = (select(true), select(false));
            assert_eq!(
                rows(&mut connection, &plain),
                rows(&mut connection, &made),
                "{threads} {plain}"
            );
        }
        // random values differ from row to row, and a cast fails only on the rows that are asked for
        let random = rows(
            &mut connection,
            &format!("SELECT count(DISTINCT random() + length(bn)) > 1000 {from}"),
        );
        assert_eq!(random, [["true"]]);
    }
    rows(&mut connection, "UPDATE tc SET digits = 'none' WHERE c >= 1000");
    let cast =
        format!("SELECT sum(digits::INTEGER) - sum(c), sum(chr(c % 90 + 33) = 'a') {from} WHERE i * 101 % 1500 < 1000");
    assert_eq!(rows(&mut connection, &cast)[0][0], "0");
}
