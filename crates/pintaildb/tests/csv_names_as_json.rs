//! The names of the columns of a CSV file given as a JSON array.

use pintaildb::Database;

#[test]
fn a_json_array_names_the_columns() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    let path = std::env::temp_dir().join(format!("pintail-csv-names-{}.csv", std::process::id()));
    std::fs::write(&path, "1,2\n").unwrap();
    let sql = format!(
        "SELECT second_name FROM read_csv('{}', names := '[\"first_name\", \"second_name\"]'::JSON)",
        path.display()
    );
    let result = conn.query(&sql);
    std::fs::remove_file(&path).unwrap();
    assert_eq!(result.unwrap().value(0, 0).try_to_string().unwrap(), "2");
}
