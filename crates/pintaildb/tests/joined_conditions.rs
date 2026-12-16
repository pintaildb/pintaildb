//! Strings of a small joined table are compared with constants once per joined row, and must give what each row does.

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
fn conditions_on_joined_strings_are_those_of_their_values() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    for sql in [
        "CREATE TABLE facts AS SELECT i, (i * 7919 % 2200)::INTEGER AS day, i % 101 AS n FROM range(200000) r(i)",
        "CREATE TABLE days AS SELECT i::INTEGER AS day, i // 7 AS week, CASE WHEN i % 19 = 0 THEN NULL ELSE \
         ['Sunday', 'Monday', 'Tuesday', '', 'a name too long to be inlined', 'Friday', 'Sun'][i % 7 + 1] END AS name FROM range(2000) r(i)",
    ] {
        rows(&mut connection, sql);
    }
    let constants = [
        "Sunday",
        "Monday",
        "",
        "Sun",
        "a name too long to be inlined",
        "a name too long to be inlineD",
        "x",
    ];
    let operators = [
        "=",
        "<>",
        "<",
        "<=",
        ">",
        ">=",
        "IS DISTINCT FROM",
        "IS NOT DISTINCT FROM",
    ];
    for threads in [1, 4] {
        rows(&mut connection, &format!("SET threads = {threads}"));
        for join in ["facts JOIN days USING (day)", "facts LEFT JOIN days USING (day)"] {
            // all of them in one query: the same strings with each operator, constant and side, more than are kept
            let select = |name: &str| {
                let mut columns = Vec::new();
                for constant in constants {
                    for op in operators {
                        columns.push(format!("sum(CASE WHEN {name} {op} '{constant}' THEN n END)"));
                        columns.push(format!("count(*) FILTER ('{constant}' {op} {name})"));
                    }
                }
                format!(
                    "SELECT week % 5 AS w, {} FROM {join} GROUP BY w ORDER BY w",
                    columns.join(", ")
                )
            };
            let made = "(CASE WHEN i >= 0 THEN name END)";
            assert_eq!(
                rows(&mut connection, &select("name")),
                rows(&mut connection, &select(made)),
                "{threads} {join}"
            );
            let select = |name: &str| {
                format!(
                    "SELECT count(*), sum(i), count({name} = 'Friday'), bool_or({name} = 'Sun') FROM {join} \
                     WHERE {name} = 'Friday' OR {name} > 'Sunday' OR ({name} <> 'Monday' AND n < 5)"
                )
            };
            assert_eq!(
                rows(&mut connection, &select("name")),
                rows(&mut connection, &select(made)),
                "{threads} {join}"
            );
        }
    }
}
