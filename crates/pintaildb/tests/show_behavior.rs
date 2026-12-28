//! What SHOW shows, a table or a setting.

use pintaildb::Database;

#[test]
fn show_of_settings_shows_no_table() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    conn.query("CREATE TABLE t(i INTEGER)").unwrap();
    assert_eq!(conn.query("SHOW main.t").unwrap().row_count(), 1);
    conn.query("SET show_behavior = 'setting'").unwrap();
    for name in ["t", "main.t"] {
        let error = conn.query(&format!("SHOW {name}")).unwrap_err().to_string();
        assert!(error.contains("does not exist"), "{name}: {error}");
    }
    conn.query("SHOW threads").unwrap();
    assert_eq!(conn.query("DESCRIBE main.t").unwrap().row_count(), 1);
}
