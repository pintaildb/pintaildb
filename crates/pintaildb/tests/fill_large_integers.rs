//! `fill` past the last known values follows the line through them exactly, also where a DOUBLE rounds the numbers.

use pintaildb::Database;

#[test]
fn the_line_goes_on_exactly_or_gives_null() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    let mut filled = |ty: &str, values: &str, order: &str| -> String {
        let sql = format!(
            "SELECT string_agg(coalesce(f::VARCHAR, 'NULL'), ' ' ORDER BY x) FROM \
             (SELECT x, y, fill(y::{ty}) OVER (ORDER BY x {order}) AS f FROM (VALUES {values}) t(x, y)) WHERE y IS NULL"
        );
        let result = connection.query(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        result.value(0, 0).try_to_string().unwrap()
    };
    // out of the range of BIGINT, which its DOUBLE is not
    let past = "(0, 1023), (1, 4611686018427388416), (2, NULL)";
    assert_eq!(filled("BIGINT", past, ""), "NULL");
    let last = "(0, -9223372036854775808), (1, -1), (2, NULL)";
    assert_eq!(filled("BIGINT", last, ""), "9223372036854775806");
    let unsigned = "(0, 0), (1, 9223372036854775807), (2, NULL), (3, NULL)";
    assert_eq!(filled("UBIGINT", unsigned, ""), "18446744073709551614 NULL");
    // the order has more digits than a DOUBLE
    let order = "(9007199254740992, 1), (9007199254740993, 3), (9007199254740994, NULL)";
    for ty in [
        "TINYINT",
        "SMALLINT",
        "INTEGER",
        "BIGINT",
        "UTINYINT",
        "USMALLINT",
        "UINTEGER",
        "UBIGINT",
    ] {
        assert_eq!(filled(ty, order, "DESC"), "5", "{ty}");
        assert_eq!(filled(ty, order, ""), "5", "{ty}");
    }
    // half a step rounds to an even distance, going down too
    assert_eq!(filled("TINYINT", "(0, 126), (10, 1), (11, NULL)", ""), "-11");
    let doubles = "(-1e-30, NULL), (0::DOUBLE, -1), (1, 4611686018427387904), (1.5, NULL), (2, NULL), (1e20, NULL)";
    assert_eq!(filled("BIGINT", doubles, ""), "-1 6917529027641081857 NULL NULL");
    // next to nothing before the first value, on a line that falls
    let falling = "(-1e-25, NULL), (0::DOUBLE, 7), (1, -9223372036854775807)";
    assert_eq!(filled("BIGINT", falling, ""), "7");
}
