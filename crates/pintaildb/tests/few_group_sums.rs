//! Integer and decimal sums of a chunk's rows by their group: up to 16 groups each add their rows in banks of
//! their own (TPC-H Q1's four groups of flag and status), more groups the rows in the order of their group, and
//! no groups the selected rows of a filter. Each must give the sum of the same values as HUGEINTs, which takes
//! none of those paths: with negative values, values large enough that 64 bits can't hold their sum, NULLs,
//! groups of strings read with their dictionary, and a filter that keeps most rows or about half of them, in
//! memory and from a file of several row groups.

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

fn fill(connection: &mut Connection) {
    let sql = "CREATE TABLE t AS SELECT i, i % 1000 AS f, \
           i % 3 AS g3, i % 16 AS g16, i % 17 AS g17, i % 200 AS g200, \
           ['A', 'N', 'R'][i % 3 + 1] AS flag, ['F', 'O'][i % 2 + 1] AS status, \
           ((i * 37 % 100000) - 5000)::BIGINT AS cents, \
           (((i * 37 % 100000) - 5000) // 100)::DECIMAL(15, 2) AS price, \
           ((i % 7) - 3) * 1000000000000000000 AS big, \
           ((i * 13 % 2000) - 1000)::INTEGER AS i32, \
           ((i * 11 % 600) - 300)::SMALLINT AS i16, \
           CASE WHEN i % 29 = 0 THEN NULL ELSE i % 5000 END AS nulls \
         FROM range(300000) r(i)";
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn check(database: &Database) {
    let mut connection = database.connect().unwrap();
    for threads in [1, 4] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        for filter in ["f < 980", "f % 2 = 0", "true"] {
            for groups in ["g3", "g16", "g17", "g200", "flag, status", ""] {
                let by = if groups.is_empty() {
                    String::new()
                } else {
                    format!("GROUP BY {groups}")
                };
                let keys = if groups.is_empty() {
                    String::new()
                } else {
                    format!("{groups}, ")
                };
                for value in ["big", "i32", "i16", "nulls", "cents"] {
                    let fast =
                        format!("SELECT {keys}sum({value}), count({value}), count(*) FROM t WHERE {filter} {by}");
                    let slow = format!(
                        "SELECT {keys}sum({value}::HUGEINT), count({value}), count(*) FROM t WHERE {filter} {by}"
                    );
                    assert_eq!(rows(&mut connection, &fast), rows(&mut connection, &slow), "{fast}");
                }
                // a decimal's sum is the sum of its cents
                let fast = format!("SELECT {keys}(sum(price) * 100)::HUGEINT FROM t WHERE {filter} {by}");
                let slow = format!(
                    "SELECT {keys}sum(((i * 37 % 100000) - 5000) // 100 * 100)::HUGEINT FROM t WHERE {filter} {by}"
                );
                assert_eq!(rows(&mut connection, &fast), rows(&mut connection, &slow), "{fast}");
            }
        }
    }
}

#[test]
fn sums_by_few_groups_match_hugeint_sums() {
    let memory = Database::open_in_memory().unwrap();
    fill(&mut memory.connect().unwrap());
    check(&memory);

    let directory = std::env::temp_dir().join(format!("pintail-few-group-sums-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("few_group_sums.db");
    let _ = std::fs::remove_file(&path);
    {
        let database = Database::open(&path, false).unwrap();
        fill(&mut database.connect().unwrap());
        database.connect().unwrap().query("CHECKPOINT").unwrap();
    }
    let file = Database::open(&path, true).unwrap();
    check(&file);
    drop(file);
    let _ = std::fs::remove_dir_all(&directory);
}
