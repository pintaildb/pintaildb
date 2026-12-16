//! Queries over files and subqueries of many columns, which look their names up in an index (`Binding::column_index`
//! from 32 columns on) and find a Parquet file's leaves by name once per file: they answer as narrow ones do.

use pintaildb::Database;

fn text(connection: &mut pintaildb::Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap();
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
                .join(",")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `COLS` columns `c0`, `c1`, ... of 1000 rows, `c<i>` being `i * 1000 + row`, in a Parquet file.
fn wide_file(connection: &mut pintaildb::Connection, dir: &str, columns: usize) -> String {
    let list = (0..columns)
        .map(|i| format!("{i} * 1000 + range AS c{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let file = format!("{dir}/wide{columns}.parquet");
    connection
        .query(&format!("COPY (SELECT {list} FROM range(1000)) TO '{file}'"))
        .unwrap();
    file
}

#[test]
fn wide_parquet_files_read_and_prune_by_name() {
    let dir = std::env::temp_dir().join(format!("pintail-wide-tables-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.to_str().unwrap().to_string();
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let file = wide_file(&mut connection, &dir, 300);
    assert_eq!(text(&mut connection, &format!("SELECT count(*) FROM '{file}'")), "1000");
    // any case of the name, the column of that name
    assert_eq!(
        text(
            &mut connection,
            &format!("SELECT sum(C250), min(c299), max(c0) FROM '{file}'")
        ),
        "250499500,299000,999"
    );
    // the statistics of the column of that name rule the filter out, or not
    assert_eq!(
        text(
            &mut connection,
            &format!("SELECT count(*) FROM '{file}' WHERE c250 > 251000")
        ),
        "0"
    );
    assert_eq!(
        text(
            &mut connection,
            &format!("SELECT count(*) FROM '{file}' WHERE c250 >= 250990")
        ),
        "10"
    );
    assert_eq!(
        text(
            &mut connection,
            &format!("SELECT count(*) FROM (DESCRIBE SELECT * FROM '{file}')")
        ),
        "300"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wide_select_lists_keep_their_alias_rules() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    for columns in [10, 100] {
        let list = (0..columns)
            .map(|i| format!("{i} AS c{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        // an entry may use the aliases before it, and not those after it
        assert_eq!(
            text(&mut connection, &format!("SELECT {list}, c3 + c7 AS s, s * 2 AS d"))
                .rsplit(',')
                .next(),
            Some("20")
        );
        let error = connection
            .query(&format!("SELECT later + 1 AS before, {list}, 5 AS later FROM range(1)"))
            .unwrap_err();
        assert!(
            error.message.contains("cannot be referenced before it is defined"),
            "{}",
            error.message
        );
        // a WHERE clause binds a table's column over a select list alias
        assert_eq!(
            text(
                &mut connection,
                "SELECT count(*) FROM (SELECT range AS c1 FROM range(9)) WHERE c1 > 4"
            ),
            "4"
        );
    }
}

#[test]
fn wide_subqueries_find_their_columns_by_name() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    for columns in [10, 100] {
        let list = (0..columns)
            .map(|i| format!("{i} AS c{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        // every column by any case of its name
        let sql = format!("SELECT C1, c{last}, x FROM (SELECT {list}, 7 AS X)", last = columns - 1);
        assert_eq!(text(&mut connection, &sql), format!("1,{},7", columns - 1));
        // a table alias that renames the columns, the renamed names
        let renamed = format!("SELECT a, b, c2 FROM (SELECT {list}) AS t(a, b)");
        assert_eq!(text(&mut connection, &renamed), "0,1,2");
    }
}
