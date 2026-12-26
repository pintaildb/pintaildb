//! The optimizer's estimates of how many groups a column of a Parquet file makes: writers store how many distinct values
//! each row group has where it has a dictionary, which says far more than the number of rows.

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

/// The rows the optimizer expects of `SELECT .. GROUP BY {columns}` over `from`.
fn groups(connection: &mut Connection, columns: &str, from: &str) -> u64 {
    let sql = format!("EXPLAIN SELECT {columns}, count(*) FROM {from} GROUP BY {columns}");
    let plan = rows(connection, &sql).concat().join("\n");
    // the first estimate is that of the aggregate, or of a projection of its rows
    let at = plan.find('~').unwrap_or_else(|| panic!("no estimate in {plan}"));
    let digits: String = plan[at + 1..]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == ',')
        .filter(char::is_ascii_digit)
        .collect();
    digits.parse().unwrap_or_else(|_| panic!("no estimate in {plan}"))
}

#[test]
fn groups_of_a_parquet_file_are_estimated_from_its_counts() {
    let folder = std::env::temp_dir().join(format!("pintaildb-distinct-counts-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("t.parquet").display().to_string();
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // 5 row groups: a few values in each, others in each, one for each row, few numbers far apart, and only NULL
    connection
        .query(&format!(
            "COPY (SELECT ['A', 'N', 'R'][1 + i % 3] AS few, 'g' || (i // 20000) || ' ' || i % 10 AS changing, \
             'u' || i AS single, (i % 4) * 1000000007 AS apart, \
             CASE WHEN i % 3 > 0 THEN 'v' || i % 7 END AS holes, NULL::VARCHAR AS nothing FROM range(100000) t(i)) \
             TO '{file}' (FORMAT parquet, ROW_GROUP_SIZE 20000)"
        ))
        .unwrap();
    let from = format!("'{file}'");
    let mut estimate = |columns: &str| groups(&mut connection, columns, &from);
    assert!(estimate("few") <= 4, "{}", estimate("few"));
    assert!(estimate("apart") <= 5, "{}", estimate("apart"));
    assert!(estimate("holes") <= 8, "{}", estimate("holes"));
    assert!(estimate("few, holes") <= 40, "{}", estimate("few, holes"));
    // row groups with values of their own are added up: 50, some of them in two row groups
    let changing = estimate("changing");
    assert!((50..=100).contains(&changing), "{changing}");
    // without a count it can be as many as there are rows
    assert!(estimate("single") > 50000, "{}", estimate("single"));
    assert!(estimate("nothing") <= 100000);
    // several files with the same values
    let other = folder.join("u.parquet").display().to_string();
    std::fs::copy(&file, &other).unwrap();
    let both = format!("read_parquet(['{file}', '{other}'])");
    let few = groups(&mut connection, "few", &both);
    assert!(few <= 8, "{few}");
    let all = format!("read_parquet(['{file}', '{other}'], maximum_files_for_stats = 2)");
    let few = groups(&mut connection, "few", &all);
    assert!(few <= 4, "{few}");
    // the groups themselves
    let sql = format!("SELECT few, count(*) FROM {both} GROUP BY few ORDER BY few");
    let expected = [["A", "66668"], ["N", "66666"], ["R", "66666"]];
    assert_eq!(rows(&mut connection, &sql), expected);
    std::fs::remove_dir_all(&folder).unwrap();
}
