//! IE, piecewise merge and ASOF joins look rows up by words made of their keys: for keys of several types, they give
//! what comparing every pair of rows gives.

use pintaildb_database::{ClientContext, DatabaseInstance};

/// The rows of `sql`, one a line.
fn text(context: &mut ClientContext, sql: &str) -> String {
    let result = context.query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| {
                    result
                        .value(column, row)
                        .try_to_string()
                        .unwrap_or_else(|_| "NULL".into())
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Keys of each type from the integer `n`, in -50..50, NULL for some rows.
const KEYS: [&str; 9] = [
    "n::INTEGER",
    "n::TINYINT",
    "(n + 50)::UBIGINT",
    "n::HUGEINT",
    "n / 4.0::DOUBLE",
    "(n / 4.0)::DECIMAL(9, 2)",
    "'a long enough prefix ' || (n + 50)",
    "TIMESTAMP '2026-01-01' + to_minutes(n)",
    // the same times at different offsets, which order by the time at UTC
    "(lpad((10 + (n + 50) // 10)::VARCHAR, 2, '0') || ':00:00+0' || ((n + 50) % 10))::TIMETZ",
];

fn database(key: &str) -> ClientContext {
    let mut context = ClientContext::new(DatabaseInstance::new());
    for (table, rows, seed) in [("l", 500, 37), ("r", 700, 61)] {
        context
            .query(&format!(
                "CREATE TABLE {table} AS SELECT i AS id, i % 5 AS k, \
                 CASE WHEN i % 11 = 0 THEN NULL ELSE {} END AS a, \
                 CASE WHEN i % 13 = 0 THEN NULL ELSE {} END AS b \
                 FROM (SELECT i, (i * {seed} + i // 7) % 100 - 50 AS n, (i * 17 + {seed}) % 100 - 50 AS m \
                 FROM range({rows}) t(i))",
                key,
                key.replace("n ", "m ").replace("n:", "m:").replace("(n)", "(m)")
            ))
            .unwrap_or_else(|e| panic!("{key}: {e:?}"));
    }
    for setting in [
        "nested_loop_join_threshold",
        "merge_join_threshold",
        "asof_loop_join_threshold",
    ] {
        context.query(&format!("SET {setting} = 0")).unwrap();
    }
    context
}

#[test]
fn range_joins_match_comparing_every_pair() {
    for key in KEYS {
        let mut context = database(key);
        for (first, second) in [("<", ">"), ("<=", ">="), (">", "<="), (">=", "<")] {
            for (condition, operator) in [
                (format!("l.a {first} r.a AND l.b {second} r.b"), "IE"),
                (format!("l.a {first} r.a"), "Merge"),
            ] {
                let select = "SELECT count(*), sum(l.id * 1000 + r.id), sum(l.id * r.id) FROM l JOIN r ON ";
                let plan = text(&mut context, &format!("EXPLAIN {select}{condition}"));
                let plan = plan.to_uppercase().replace('_', " ");
                assert!(plan.contains(&operator.to_uppercase()), "{key}, {condition}: {plan}");
                let joined = text(&mut context, &format!("{select}{condition}"));
                let pairs = text(&mut context, &format!("{select}coalesce({condition}, false)"));
                assert_eq!(joined, pairs, "{key}: {condition}");
            }
        }
    }
}

#[test]
fn asof_joins_match_comparing_every_pair() {
    for key in KEYS {
        let mut context = database(key);
        for (op, closest) in [(">=", "max"), (">", "max"), ("<=", "min"), ("<", "min")] {
            for equal in ["l.k = r.k AND ", ""] {
                // the closest key of each left row, which rows with equal keys share
                let pairs = format!(
                    "SELECT l.id, (SELECT {closest}(r.a) FROM r WHERE {equal}coalesce(l.a {op} r.a, false)) AS found FROM l"
                );
                let on = format!("{equal}l.a {op} r.a");
                let plan = text(&mut context, &format!("EXPLAIN SELECT * FROM l ASOF JOIN r ON {on}"));
                assert!(plan.to_uppercase().contains("ASOF"), "{plan}");
                let expected = text(&mut context, &format!("{pairs} ORDER BY l.id"));
                let left = format!("SELECT l.id, r.a FROM l ASOF LEFT JOIN r ON {on} ORDER BY l.id");
                assert_eq!(text(&mut context, &left), expected, "{key}: {on}");
                let inner = format!("SELECT l.id, r.a FROM l ASOF JOIN r ON {on} ORDER BY l.id");
                let found = format!("SELECT * FROM ({pairs}) WHERE found IS NOT NULL ORDER BY id");
                assert_eq!(text(&mut context, &inner), text(&mut context, &found), "{key}: {on}");
                // every right row comes out, those no left row found once
                let full = format!(
                    "SELECT count(DISTINCT r.id), count(*) - count(l.id) = 700 - count(DISTINCT r.id) \
                     FILTER (l.id IS NOT NULL), count(DISTINCT l.id) FROM l ASOF FULL JOIN r ON {on}"
                );
                assert_eq!(text(&mut context, &full), "700 true 500", "{key}: {on}");
            }
        }
    }
}
