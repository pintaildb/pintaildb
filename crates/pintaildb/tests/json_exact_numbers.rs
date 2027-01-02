//! Numbers in a JSON column that a double would round: what is written or extracted has all their digits.

use pintaildb::{Connection, Database};

fn connection() -> Connection {
    Database::open_in_memory().unwrap().connect().unwrap()
}

fn value(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.value(0, 0).try_to_string().unwrap()
}

const NUMBERS: [&str; 6] = [
    "12345678901234.56789",
    "-0.12345678901234567890123",
    "1e-400",
    "9007199254740993.5",
    "1.00000000000000000001E5",
    "123456789012345678901234567890",
];

#[test]
fn functions_keep_all_digits() {
    let mut connection = connection();
    for number in NUMBERS {
        let document = format!("'{{\"a\":[{number}]}}'::JSON");
        for (sql, expected) in [
            (format!("SELECT to_json({document})"), format!("{{\"a\":[{number}]}}")),
            (
                format!("SELECT json_extract({document}, '$')"),
                format!("{{\"a\":[{number}]}}"),
            ),
            (format!("SELECT json_extract({document}, '$.a[0]')"), number.to_string()),
            (format!("SELECT {document} ->> '$.a[0]'"), number.to_string()),
            (
                format!("SELECT json_object('b', {document})"),
                format!("{{\"b\":{{\"a\":[{number}]}}}}"),
            ),
            (format!("SELECT json_type({document}, '$.a[0]')"), "DOUBLE".to_string()),
        ] {
            assert_eq!(value(&mut connection, &sql), expected, "{sql}");
        }
        let sql = format!("SELECT json_contains({document}, '{number}')");
        assert_eq!(value(&mut connection, &sql), "true", "{sql}");
    }
}

#[test]
fn numbers_a_double_holds_are_written_as_before() {
    let mut connection = connection();
    for (number, expected) in [
        ("1.50", "1.5"),
        ("0.1", "0.1"),
        ("1e2", "100.0"),
        ("-0.0", "-0.0"),
        ("0.30000000000000004", "0.30000000000000004"),
        ("1.7976931348623157e308", "1.7976931348623157e308"),
        ("5e-324", "5e-324"),
        ("9223372036854775807", "9223372036854775807"),
    ] {
        let sql = format!("SELECT json_extract('[{number}]'::JSON, '$[0]')");
        assert_eq!(value(&mut connection, &sql), expected, "{sql}");
    }
}

#[test]
fn the_same_number_written_in_two_ways_is_equal() {
    let mut connection = connection();
    for (x, y, equal) in [
        ("0.1", "0.10000000000000000555", "true"),
        ("12345678901234.56789", "12345678901234.567890", "true"),
        ("1.50e-400", "15e-401", "true"),
        ("0.1", "0.10000000000000003", "false"),
        // whole numbers are exact
        (
            "123456789012345678901234567890",
            "123456789012345678901234567891",
            "false",
        ),
    ] {
        for (x, y) in [(x, y), (y, x)] {
            let sql = format!("SELECT json_contains('{{\"a\":[{x}]}}'::JSON, '{y}')");
            assert_eq!(value(&mut connection, &sql), equal, "{sql}");
        }
    }
}

#[test]
fn a_file_keeps_all_digits() {
    let mut connection = connection();
    let file = std::env::temp_dir().join(format!("pintaildb-json-exact-{}.json", std::process::id()));
    for number in NUMBERS {
        let sql = format!(
            "COPY (SELECT '{{\"a\":{number}}}'::JSON AS j, ['{number}'::JSON] AS l) TO '{}' (FORMAT json)",
            file.display()
        );
        connection.query(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        let written = std::fs::read_to_string(&file).unwrap();
        assert_eq!(
            written.trim_end(),
            format!("{{\"j\":{{\"a\":{number}}},\"l\":[{number}]}}")
        );
    }
    std::fs::remove_file(file).unwrap();
}
