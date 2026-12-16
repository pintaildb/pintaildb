//! A GROUP BY of few groups adds the values of each group of a chunk together (`UpdateStatesClustered`): counts and
//! sums of integers and DECIMALs of 64 bits or fewer. Its results must be those of the aggregates that take each row
//! into its group's state: `sum` of HUGEINT values and `count` of a column, for rows in runs of their group and
//! rows mixed, filtered rows, NULLs, and values too large to add in 64 bits.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut rows: Vec<Vec<String>> = (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect()
        })
        .collect();
    rows.sort();
    rows
}

#[test]
fn sums_of_few_groups_are_those_of_each_row_in_turn() {
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    c.query(
        "CREATE TABLE t AS SELECT i, \
         i // 5000 % 4 AS run, i % 7 AS mixed, \
         (i * 37 % 1000)::SMALLINT AS small, (i * 7919 % 100000)::INTEGER AS mid, \
         i * 1000003 AS big, (i % 2 * 2 - 1) * 4611686018427387904 + i AS huge, \
         (i * 13 % 100000)::DECIMAL(15,2) AS price, \
         CASE WHEN i % 11 = 0 THEN NULL ELSE i END AS nullable \
         FROM range(200000) r(i)",
    )
    .unwrap();
    for threads in [1, 4] {
        c.query(&format!("PRAGMA threads={threads}")).unwrap();
        for group in ["run", "mixed", "run * 7 + mixed"] {
            for filter in ["true", "i % 3 <> 0", "i < 150000"] {
                for column in ["small", "mid", "big", "huge", "price", "nullable"] {
                    // the same sums over 128-bit values, which take each row in turn
                    let wide = if column == "price" {
                        "price::DECIMAL(38,2)".to_string()
                    } else {
                        format!("{column}::HUGEINT")
                    };
                    let fast = format!("SELECT {group}, sum({column}), count(*) FROM t WHERE {filter} GROUP BY ALL");
                    let slow = format!("SELECT {group}, sum({wide}), count(i) FROM t WHERE {filter} GROUP BY ALL");
                    assert_eq!(rows(&mut c, &fast), rows(&mut c, &slow), "{fast} on {threads} threads");
                }
            }
        }
    }
}
