//! The excel extension, compiled in: COPY TO xlsx in each MODE, and the files read back with read_xlsx.

use pintaildb::Database;

/// The rows of `sql`, each value as text ("NULL" for a NULL).
fn rows(con: &mut pintaildb::Connection, sql: &str) -> Vec<Vec<String>> {
    let result = con.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.names.len())
                .map(|column| {
                    let value = result.value(column, row);
                    if value.is_null() {
                        "NULL".to_string()
                    } else {
                        value.try_to_string().unwrap()
                    }
                })
                .collect()
        })
        .collect()
}

fn error(con: &mut pintaildb::Connection, sql: &str) -> String {
    match con.query(sql) {
        Ok(_) => panic!("{sql} did not fail"),
        Err(error) => error.to_string(),
    }
}

#[test]
fn copy_to_xlsx_and_read_back() {
    let directory = std::env::temp_dir().join(format!("pintail-excel-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let file = directory.join("t.xlsx");
    let path = file.to_str().unwrap();
    let db = Database::open_in_memory().unwrap();
    let mut con = db.connect().unwrap();

    // every kind of cell, with a header, and the types it reads back as
    con.query(&format!(
        "COPY (SELECT i, i * 1.5 AS d, 'x<&>' || i AS s, i % 2 = 0 AS b, DATE '2024-01-01' + i::INT AS dt, \
         TIMESTAMP '2024-01-01 12:30:00' AS ts, TIME '06:00:00' AS t, NULL::INT AS n FROM range(3) r(i)) \
         TO '{path}' (FORMAT xlsx, HEADER true)"
    ))
    .unwrap();
    assert_eq!(
        rows(
            &mut con,
            &format!("SELECT column_name, column_type FROM (DESCRIBE FROM '{path}')")
        ),
        [
            ["i", "DOUBLE"],
            ["d", "DOUBLE"],
            ["s", "VARCHAR"],
            ["b", "BOOLEAN"],
            ["dt", "DATE"],
            ["ts", "TIMESTAMP"],
            ["t", "TIME"],
            ["n", "DOUBLE"],
        ]
    );
    assert_eq!(
        rows(&mut con, &format!("SELECT * FROM read_xlsx('{path}')")),
        [
            [
                "0.0",
                "0.0",
                "x<&>0",
                "true",
                "2024-01-01",
                "2024-01-01 12:30:00",
                "06:00:00",
                "NULL"
            ],
            [
                "1.0",
                "1.5",
                "x<&>1",
                "false",
                "2024-01-02",
                "2024-01-01 12:30:00",
                "06:00:00",
                "NULL"
            ],
            [
                "2.0",
                "3.0",
                "x<&>2",
                "true",
                "2024-01-03",
                "2024-01-01 12:30:00",
                "06:00:00",
                "NULL"
            ],
        ]
    );

    // MODE 'append' adds a sheet; a name that is there is an error
    con.query(&format!(
        "COPY (SELECT 42 AS answer) TO '{path}' (FORMAT xlsx, HEADER true, SHEET 'Second', MODE 'append')"
    ))
    .unwrap();
    assert_eq!(
        rows(
            &mut con,
            &format!("SELECT * FROM read_xlsx('{path}', sheet = 'Second')")
        ),
        [["42.0"]]
    );
    assert_eq!(
        rows(&mut con, &format!("SELECT count(*) FROM read_xlsx('{path}')")),
        [["3"]]
    );
    let message = error(
        &mut con,
        &format!("COPY (SELECT 1) TO '{path}' (FORMAT xlsx, SHEET 'second', MODE 'append')"),
    );
    assert!(message.contains("Sheet 'second' already exists"), "{message}");

    // MODE 'replace' rewrites a sheet and keeps the others
    con.query(&format!(
        "COPY (SELECT 'new' AS v) TO '{path}' (FORMAT xlsx, HEADER true, SHEET 'Sheet1', MODE 'replace')"
    ))
    .unwrap();
    assert_eq!(rows(&mut con, &format!("SELECT * FROM '{path}'")), [["new"]]);
    assert_eq!(
        rows(
            &mut con,
            &format!("SELECT * FROM read_xlsx('{path}', sheet = 'Second')")
        ),
        [["42.0"]]
    );
    let message = error(
        &mut con,
        &format!("COPY (SELECT 1) TO '{path}' (FORMAT xlsx, SHEET 'Missing', MODE 'replace')"),
    );
    assert!(message.contains("Sheet 'Missing' not found"), "{message}");
    // nothing is left beside the workbook
    let leftovers: Vec<_> = std::fs::read_dir(&directory)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().contains(".xlsxapp.tmp."))
        .collect();
    assert!(leftovers.is_empty());

    // MODE 'append' of a file that is not there writes a new one
    let fresh = directory.join("fresh.xlsx");
    let fresh = fresh.to_str().unwrap();
    con.query(&format!(
        "COPY (SELECT 1 AS a) TO '{fresh}' (FORMAT xlsx, HEADER true, MODE 'append')"
    ))
    .unwrap();
    assert_eq!(rows(&mut con, &format!("SELECT a FROM '{fresh}'")), [["1.0"]]);

    // COPY FROM into a table of its own types
    con.query("CREATE TABLE t (i INT, d DOUBLE, s VARCHAR, b BOOLEAN, dt DATE, ts TIMESTAMP, t TIME, n INT)")
        .unwrap();
    std::fs::remove_file(path).unwrap();
    con.query(&format!(
        "COPY (SELECT 7 AS i, 0.5 AS d, 's' AS s, true AS b, DATE '2000-02-29' AS dt, \
         TIMESTAMP '2000-01-01 00:00:01' AS ts, TIME '23:59:59' AS t, 3 AS n) TO '{path}' (FORMAT xlsx, HEADER true)"
    ))
    .unwrap();
    con.query(&format!("COPY t FROM '{path}' (FORMAT xlsx, HEADER true)"))
        .unwrap();
    assert_eq!(
        rows(&mut con, "SELECT * FROM t"),
        [[
            "7",
            "0.5",
            "s",
            "true",
            "2000-02-29",
            "2000-01-01 00:00:01",
            "23:59:59",
            "3"
        ]]
    );
    con.query("CREATE TABLE narrow (a INT)").unwrap();
    let message = error(
        &mut con,
        &format!("COPY narrow FROM '{path}' (FORMAT xlsx, HEADER true)"),
    );
    assert!(
        message.contains("column count mismatch: expected 1 columns but found 8"),
        "{message}"
    );

    std::fs::remove_dir_all(&directory).unwrap();
}
