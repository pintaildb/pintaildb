//! Errors that say what to type instead.

use pintaildb::{Connection, Database};

fn connection() -> Connection {
    Database::open_in_memory().unwrap().connect().unwrap()
}

fn error(connection: &mut Connection, sql: &str) -> String {
    match connection.query(sql) {
        Ok(_) => panic!("{sql}: no error"),
        Err(error) => error.to_string(),
    }
}

#[test]
fn a_folder_and_parquet_files_of_different_types_say_what_to_type() {
    let folder = std::env::temp_dir().join(format!("pintaildb-error-hints-{}.d", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let folder_text = folder.display().to_string();
    let mut connection = connection();

    let message = error(&mut connection, &format!("FROM '{folder_text}'"));
    assert!(message.contains("It is a folder"), "{message}");
    assert!(
        message.contains(&format!("FROM '{folder_text}/*.parquet'")),
        "{message}"
    );

    connection
        .query(&format!(
            "COPY (SELECT DATE '2020-01-01' AS a) TO '{folder_text}/1.parquet'"
        ))
        .unwrap();
    connection
        .query(&format!("COPY (SELECT 'x' AS a) TO '{folder_text}/2.parquet'"))
        .unwrap();
    let pattern = format!("{folder_text}/*.parquet");
    let message = error(&mut connection, &format!("FROM '{pattern}'"));
    let example = format!("FROM read_parquet('{pattern}', union_by_name = true);");
    assert!(message.ends_with(&example), "{message}");
    // the example runs
    connection.query(&example).unwrap();

    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn without_external_access_no_error_says_what_is_on_disk() {
    let folder = std::env::temp_dir().join(format!("pintaildb-error-hints-closed-{}.d", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("data.unknown");
    std::fs::write(&file, "x").unwrap();
    let mut connection = connection();
    connection.query("SET enable_external_access = false").unwrap();

    for path in [&folder, &file, &folder.join("missing.unknown")] {
        let path = path.display().to_string();
        let message = error(&mut connection, &format!("FROM '{path}'"));
        let plain = format!("Catalog Error: Table with name {path} does not exist!");
        assert!(message.starts_with(&plain), "{message}");
        // without the path and the line of the query, as a temporary folder can have the word in its own name
        let said = message.split("\n\nLINE ").next().unwrap().replace(&path, "");
        assert!(!said.contains("folder"), "{message}");
    }

    std::fs::remove_dir_all(&folder).unwrap();
}
