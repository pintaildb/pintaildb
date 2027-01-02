//! Values in a CSV file that the detection of its quotes and delimiter once changed or left out, without an error.

use pintaildb::{Connection, Database};

fn value(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.value(0, 0).try_to_string().unwrap()
}

fn path(name: &str) -> String {
    let file = std::env::temp_dir().join(format!("pintaildb-csv-back-{}-{name}.csv", std::process::id()));
    file.display().to_string()
}

/// Writes `query` and loads the file into a table of the same columns: how many rows differ. Nothing is said of the
/// quotes and the delimiter; an empty text in quotes would be a NULL by default.
fn differing_rows(connection: &mut Connection, query: &str, name: &str) -> String {
    let file = path(name);
    for sql in [
        format!("CREATE OR REPLACE TABLE written AS {query}"),
        "CREATE OR REPLACE TABLE loaded AS FROM written LIMIT 0".to_string(),
        format!("COPY written TO '{file}'"),
        format!("COPY loaded FROM '{file}' (ALLOW_QUOTED_NULLS false)"),
    ] {
        connection.query(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    std::fs::remove_file(file).unwrap();
    value(
        connection,
        "SELECT (SELECT count(*) FROM (FROM written EXCEPT ALL FROM loaded)) \
         + (SELECT count(*) FROM (FROM loaded EXCEPT ALL FROM written))",
    )
}

#[test]
fn what_a_copy_wrote_is_loaded_as_it_was() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    for (name, query) in [
        (
            "single",
            "SELECT * FROM (VALUES (1, '''x'''), (2, 'it''s'), (3, '''2024-01-01'''), (4, ' ''y'' ')) t(id, v)",
        ),
        (
            "single_late",
            "SELECT i, CASE WHEN i = 1500 THEN '''x''' ELSE 'plain' END AS v FROM range(4000) t(i)",
        ),
        (
            "empty",
            "SELECT i, CASE WHEN i = 3000 THEN 'He said \"hi\"' WHEN i % 3 = 0 THEN '' WHEN i % 3 = 1 THEN 'plain' END \
             AS v FROM range(4000) t(i)",
        ),
        ("one", "SELECT * FROM (VALUES ('a'), ('b'), ('x;y'), ('z;w')) t(c0)"),
        ("one_tab", "SELECT * FROM (VALUES ('a'), ('b'), (E'x\\ty')) t(\"c|0\")"),
    ] {
        assert_eq!(differing_rows(&mut connection, query, name), "0", "{name}");
    }
}

#[test]
fn a_last_line_with_a_delimiter_does_not_drop_the_lines_before() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let file = path("lines");
    std::fs::write(&file, "c0\nv0\na;b\n").unwrap();
    for (options, rows) in [("", "2"), (", header = true", "2"), (", header = false", "3")] {
        let sql = format!("SELECT count(*) FROM read_csv('{file}'{options})");
        assert_eq!(value(&mut connection, &sql), rows, "{sql}");
    }
    // notes above a table of two columns are still left out
    std::fs::write(&file, "some notes\nmore\na;b\n1;2\n3;4\n").unwrap();
    let sql = format!("SELECT sum(a + b)::VARCHAR FROM read_csv('{file}')");
    assert_eq!(value(&mut connection, &sql), "10");
    std::fs::remove_file(file).unwrap();
}
