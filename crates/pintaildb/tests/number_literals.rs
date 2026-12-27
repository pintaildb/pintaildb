//! Numbers as they are written in a query.

use pintaildb::Database;

#[test]
fn a_decimal_can_have_underscores_before_its_point() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    for (number, expected) in [
        ("1_000.5", "1000.5"),
        ("1_2.", "12"),
        ("1_0_0.2_5", "100.25"),
        ("-1_000.5", "-1000.5"),
        ("1_000_000_000_000_000_000_000.5", "1000000000000000000000.5"),
    ] {
        let result = conn
            .query(&format!("SELECT {number}"))
            .unwrap_or_else(|error| panic!("{number}: {error}"));
        assert_eq!(result.value(0, 0).try_to_string().unwrap(), expected, "{number}");
    }
}
