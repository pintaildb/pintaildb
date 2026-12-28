//! A cast of a DECIMAL to one of a smaller scale takes every value that fits.

use pintaildb::Database;

#[test]
fn values_with_all_digits_fit_a_smaller_scale() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    let mut cast = |sql: String| {
        let result = connection.query(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        result.value(0, 0).try_to_string().unwrap()
    };
    for scale in 1..38 {
        let whole = "9".repeat(38 - scale);
        let ones = "1".repeat(scale);
        let sql = format!("SELECT '{whole}.{ones}'::DECIMAL(38, {scale})::DECIMAL(38, 0)");
        assert_eq!(cast(sql), whole, "scale {scale}");
        let sql = format!("SELECT '-{whole}.{ones}'::DECIMAL(38, {scale})::DECIMAL(38, 0)");
        assert_eq!(cast(sql), format!("-{whole}"), "scale {scale}");
    }
    let sql = "SELECT TRY_CAST('99.99'::DECIMAL(38, 2) AS DECIMAL(2, 0))";
    assert_eq!(cast(sql.to_string()), "NULL");
}
