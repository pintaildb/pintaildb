//! The weeks and years of the first dates there are, whose first of January lies before them.

use pintaildb::Database;

#[test]
fn the_first_dates_have_weeks() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    let from = "FROM (VALUES (DATE '5877642-06-25 (BC)')) t(d)";
    for (part, expected) in [
        ("weekofyear(d)", "26"),
        ("isoyear(d)", "-5877641"),
        ("dayofyear(d)", "176"),
        ("strftime(d, '%G %j %U %W %V')", "-5877641 176 25 25 26"),
    ] {
        let result = connection.query(&format!("SELECT {part} {from}")).unwrap();
        assert_eq!(result.value(0, 0).try_to_string().unwrap(), expected, "{part}");
    }
}
