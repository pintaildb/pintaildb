//! Values that a Parquet file has to give back as they were written, and columns that its readers find.

use pintaildb::{Connection, Database};
use std::path::PathBuf;

fn connection() -> Connection {
    Database::open_in_memory().unwrap().connect().unwrap()
}

fn rows(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let row = |row| {
        let values = (0..result.column_count()).map(|column| result.try_value(column, row).unwrap());
        values
            .map(|value| value.try_to_string().unwrap())
            .collect::<Vec<_>>()
            .join("|")
    };
    (0..result.row_count()).map(row).collect::<Vec<_>>().join(" ")
}

fn path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("pintaildb-parquet-exact-{}-{name}", std::process::id()))
}

#[test]
fn far_apart_integers_of_32_bits_can_be_read_back() {
    let mut connection = connection();
    for (ty, values, bytes) in [
        (
            "INTEGER",
            "-2147483648, 2147483647",
            "80100802FFFFFFFF0F010000000000000000",
        ),
        (
            "INTEGER",
            "-2147483648, 1881417620, -297",
            "80100803FFFFFFFF0FF9A2A1820E1F00000000000000",
        ),
        ("UINTEGER", "2147483648, 0, 4294967295", "80100803FFFFFFFF0F"),
        ("BIGINT", "-9223372036854775808, 9223372036854775807", "801008"),
    ] {
        let file = path("delta");
        let file = file.display();
        connection
            .query(&format!(
                "COPY (SELECT unnest([{values}])::{ty} AS v) TO '{file}' (FORMAT parquet, COMPRESSION uncompressed, \
                 PARQUET_VERSION v2, DICTIONARY_SIZE_LIMIT 0)"
            ))
            .unwrap();
        let read = rows(&mut connection, &format!("FROM read_parquet('{file}')"));
        assert_eq!(read, values.replace(',', ""), "{ty}");
        let sql = format!("SELECT contains(hex(content), '{bytes}') FROM read_blob('{file}')");
        assert_eq!(rows(&mut connection, &sql), "true", "{ty}: {values}");
        std::fs::remove_file(file.to_string()).unwrap();
    }
}

#[test]
fn a_nan_keeps_its_sign() {
    let mut connection = connection();
    for ty in ["FLOAT", "DOUBLE"] {
        let file = path("nan");
        let file = file.display();
        connection
            .query(&format!(
                "COPY (SELECT i, (CASE WHEN i % 2 = 0 THEN 'NaN' ELSE '-NaN' END)::{ty} AS x FROM range(4096) t(i)) \
                 TO '{file}' (FORMAT parquet)"
            ))
            .unwrap();
        let sql = format!("SELECT count_if(signbit(x) = (i % 2 = 1)) FROM read_parquet('{file}')");
        assert_eq!(rows(&mut connection, &sql), "4096", "{ty}");
        let sql = format!("SELECT count(*) FROM read_parquet('{file}') WHERE x = 'NaN'::{ty}");
        assert_eq!(rows(&mut connection, &sql), "4096", "{ty}");
        std::fs::remove_file(file.to_string()).unwrap();
    }
}

#[test]
fn a_max_is_a_value_of_the_column_where_a_nan_is_only_possible() {
    let file = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/float_bounds_without_nan_count.parquet");
    let mut connection = connection();
    let sql = format!(
        "SELECT max(doubles), max(floats) FROM read_parquet('{}', can_have_nan := true)",
        file.display()
    );
    assert_eq!(rows(&mut connection, &sql), "98.98346963218356|99.441986");
}

#[test]
fn a_schema_finds_the_element_of_a_list_by_any_name() {
    let mut connection = connection();
    let file = path("lists");
    let file = file.display();
    connection
        .query(&format!(
            "COPY (SELECT [[1, 2], [], NULL] AS l) TO '{file}' (FORMAT parquet)"
        ))
        .unwrap();
    for (outer, inner) in [("element", "list"), ("item", "array"), ("bag", "x")] {
        let sql = format!(
            "FROM read_parquet('{file}', schema = MAP {{'l': {{name: 'l', type: 'INTEGER[][]', default_value: NULL, \
             children: MAP {{'{outer}': {{name: 'element', type: 'INTEGER[]', default_value: NULL, \
             children: MAP {{'{inner}': {{name: 'element', type: 'INTEGER', default_value: 7, children: NULL}}}}}}}}}}}})"
        );
        assert_eq!(rows(&mut connection, &sql), "[[1, 2], [], NULL]", "{outer}, {inner}");
    }
    std::fs::remove_file(file.to_string()).unwrap();
}

#[test]
fn escaped_partition_values_get_their_types() {
    let mut connection = connection();
    let directory = path("partitions");
    let directory = directory.display();
    connection
        .query(&format!(
            "COPY (SELECT TIMESTAMP '2024-01-01 12:30:00' AS ts, TIME '12:30:00' AS t, 1 AS v) TO '{directory}' \
             (FORMAT parquet, PARTITION_BY (ts, t))"
        ))
        .unwrap();
    let sql = format!("SELECT typeof(ts), typeof(t), ts, t, v FROM read_parquet('{directory}/**/*.parquet')");
    assert_eq!(
        rows(&mut connection, &sql),
        "TIMESTAMP|TIME|2024-01-01 12:30:00|12:30:00|1"
    );
    let sql = format!("SELECT typeof(ts), typeof(t), ts, t FROM read_blob('{directory}/**/*.parquet')");
    assert_eq!(
        rows(&mut connection, &sql),
        "TIMESTAMP|TIME|2024-01-01 12:30:00|12:30:00"
    );
    std::fs::remove_dir_all(directory.to_string()).unwrap();
}

/// The footer of this file says that it has no rows, and that its row group has six.
#[test]
fn a_file_has_the_rows_of_its_row_groups() {
    let file = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rows_only_in_row_groups.parquet");
    let sql = format!("SELECT id FROM '{}' ORDER BY id", file.display());
    assert_eq!(rows(&mut connection(), &sql), "1 2 3 4 5 6");
    // a column of structs is read another way
    let sql = format!(
        "SELECT id, len(phoneNumbers.phone) FROM '{}' WHERE phoneNumbers IS NOT NULL ORDER BY id",
        file.display()
    );
    assert_eq!(rows(&mut connection(), &sql), "3|0 4|1 5|1 6|3");
}

/// A HUGEINT and a UHUGEINT come back as what they were, also inside a struct, a list and a map, with and without a
/// dictionary; an IPv6 address is made of them.
#[test]
fn integers_of_128_bits_keep_all_digits() {
    let mut connection = connection();
    connection
        .query(
            "CREATE TABLE wide AS SELECT i, h, u, {'a': h, 'b': i} AS s, [h, NULL] AS l, MAP {i: u} AS m FROM (VALUES \
             (1, 170141183460469231731687303715884105727::HUGEINT, 340282366920938463463374607431768211455::UHUGEINT), \
             (2, (-170141183460469231731687303715884105728)::HUGEINT, 0::UHUGEINT), \
             (3, 999999999999999999999999999999, 9223372036854775807), (4, NULL, NULL), (5, -1, 1), \
             (6, 9007199254740993, 9007199254740993)) t(i, h, u)",
        )
        .unwrap();
    for options in [
        "",
        ", DICTIONARY_SIZE_LIMIT 0",
        ", PARQUET_VERSION v2",
        ", ROW_GROUP_SIZE 2048",
    ] {
        let file = path("wide.parquet");
        let file = file.display();
        let source = "(FROM wide, range(1000) r(n))";
        connection
            .query(&format!("COPY {source} TO '{file}' (FORMAT parquet{options})"))
            .unwrap();
        let types = "SELECT typeof(COLUMNS(* EXCLUDE (n))) FROM";
        assert_eq!(
            rows(&mut connection, &format!("{types} '{file}' LIMIT 1")),
            rows(
                &mut connection,
                &format!("{types} wide CROSS JOIN range(1) r(n) LIMIT 1")
            ),
            "{options}"
        );
        for (a, b) in [
            (format!("'{file}'"), source),
            (source.to_string(), &format!("'{file}'")),
        ] {
            let sql = format!("SELECT count(*) FROM (FROM {a} EXCEPT ALL FROM {b})");
            assert_eq!(rows(&mut connection, &sql), "0", "{options}: {sql}");
        }
        for (filter, count) in [
            ("h = 999999999999999999999999999999", "1000"),
            ("h < -1", "1000"),
            ("h = 9007199254740992", "0"),
            ("u > 9223372036854775807", "1000"),
            ("s.a = 9007199254740993", "1000"),
        ] {
            let sql = format!("SELECT count(*) FROM '{file}' WHERE {filter}");
            assert_eq!(rows(&mut connection, &sql), count, "{options}: {sql}");
        }
        std::fs::remove_file(file.to_string()).unwrap();
    }
}

const SCHEMA: &str = "SELECT name, type, type_length, converted_type, \"precision\", scale FROM parquet_schema";

/// A sum of integers is a HUGEINT, which other programs read as a DECIMAL. In a file with a value of more than 38 digits
/// the column is bytes for them, and both read as HUGEINT together.
#[test]
fn integers_of_128_bits_are_decimals_where_they_fit() {
    let mut connection = connection();
    let most = "9".repeat(38);
    let decimal = "FIXED_LEN_BYTE_ARRAY|16|DECIMAL|38|0";
    let bytes = "FIXED_LEN_BYTE_ARRAY|16|NULL|NULL|NULL";
    for (number, (h, u, stored_h, stored_u)) in [
        (
            "(SELECT sum(i) FROM range(10) t(i))".to_string(),
            "45".to_string(),
            decimal,
            decimal,
        ),
        (format!("-{most}"), most.clone(), decimal, decimal),
        (format!("-1{}", "0".repeat(38)), most.clone(), bytes, decimal),
        ("1".to_string(), format!("1{}", "0".repeat(38)), decimal, bytes),
    ]
    .iter()
    .enumerate()
    {
        let file = path(&format!("forms-{number}.parquet"));
        // the large value is in the first of several row groups
        connection
            .query(&format!(
                "COPY (SELECT i, if(i = 5, {h}, nullif(i, 7))::HUGEINT AS h, \
                 if(i = 5, {u}, nullif(i, 7))::UHUGEINT AS u FROM range(5000) t(i)) \
                 TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 2048)",
                file.display()
            ))
            .unwrap();
        let sql = format!("{SCHEMA}('{}') OFFSET 2", file.display());
        assert_eq!(
            rows(&mut connection, &sql),
            format!("h|{stored_h} u|{stored_u}"),
            "{h} {u}"
        );
        let sql = format!(
            "SELECT typeof(h), typeof(u), h = {h}, u = {u} FROM '{}' WHERE i = 5",
            file.display()
        );
        assert_eq!(rows(&mut connection, &sql), "HUGEINT|UHUGEINT|true|true");
        let sql = format!(
            "SELECT count(*) FROM parquet_metadata('{}') WHERE path_in_schema <> 'i' AND bloom_filter_offset IS NOT NULL",
            file.display()
        );
        assert_eq!(rows(&mut connection, &sql), "0");
    }
    let all = path("forms-*.parquet");
    let sql = format!(
        "SELECT typeof(any_value(h)), typeof(any_value(u)), count(*), min(h), max(u) FROM '{}'",
        all.display()
    );
    let expected = format!("HUGEINT|UHUGEINT|20000|-1{zeros}|1{zeros}", zeros = "0".repeat(38));
    assert_eq!(rows(&mut connection, &sql), expected);
    for number in 0..4 {
        std::fs::remove_file(path(&format!("forms-{number}.parquet"))).unwrap();
    }
}

/// The metadata counts only for a column of its path that is stored as such a number is. Everything else is read as its
/// own schema says.
#[test]
fn names_of_wide_integers_that_do_not_fit_are_ignored() {
    let mut connection = connection();
    let file = path("names.parquet");
    let file = file.display();
    let columns = "1::DECIMAL(38, 0) AS d, 2::DECIMAL(38, 1) AS e, 3::DECIMAL(37, 0) AS f, uuid() AS g, 5 AS i, \
                   {'a.b': 6::DECIMAL(38, 0)} AS s";
    for (entry, d, s) in [
        ("", "DECIMAL(38,0)", "STRUCT(\"a.b\" DECIMAL(38,0))"),
        ("no list", "DECIMAL(38,0)", "STRUCT(\"a.b\" DECIMAL(38,0))"),
        (
            "[7,[],[\"HUGEINT\"],[\"BIGINT\",\"d\"],[\"HUGEINT\",\"D\"],[\"HUGEINT\",\"s\",\"a\",\"b\"],[\"HUGEINT\",\"gone\"]]",
            "DECIMAL(38,0)",
            "STRUCT(\"a.b\" DECIMAL(38,0))",
        ),
        (
            "[[\"HUGEINT\",\"d\"],[\"HUGEINT\",\"e\"],[\"HUGEINT\",\"f\"],[\"HUGEINT\",\"g\"],[\"HUGEINT\",\"i\"],\
             [\"UHUGEINT\",\"s\",\"a.b\"]]",
            "HUGEINT",
            "STRUCT(\"a.b\" UHUGEINT)",
        ),
    ] {
        connection
            .query(&format!(
                "COPY (SELECT {columns}) TO '{file}' (FORMAT parquet, KV_METADATA {{'pintaildb.wide_integers': '{entry}'}})"
            ))
            .unwrap();
        let sql = format!(
            "SELECT typeof(d), typeof(e), typeof(f), typeof(g), typeof(i), typeof(s), d::INTEGER, e::INTEGER, f::INTEGER, i \
             FROM '{file}'"
        );
        assert_eq!(
            rows(&mut connection, &sql),
            format!("{d}|DECIMAL(38,1)|DECIMAL(37,0)|UUID|INTEGER|{s}|1|2|3|5"),
            "{entry}"
        );
    }
    std::fs::remove_file(file.to_string()).unwrap();
}

/// A cast keeps the DOUBLE that earlier versions wrote.
#[test]
fn a_cast_writes_a_sum_as_double() {
    let mut connection = connection();
    let file = path("double.parquet");
    let file = file.display();
    connection
        .query(&format!(
            "COPY (SELECT sum(i)::DOUBLE AS h FROM range(10) t(i)) TO '{file}' (FORMAT parquet)"
        ))
        .unwrap();
    assert_eq!(
        rows(&mut connection, &format!("SELECT typeof(h), h FROM '{file}'")),
        "DOUBLE|45.0"
    );
    std::fs::remove_file(file.to_string()).unwrap();
}

/// A column that says UHUGEINT and has a negative number was changed by another program.
#[test]
fn a_negative_number_is_no_uhugeint() {
    let mut connection = connection();
    let file = path("negative.parquet");
    let file = file.display();
    for (values, error) in [("(1), (NULL), (-1)", true), ("(1), (NULL), (2)", false)] {
        connection
            .query(&format!(
                "COPY (SELECT v::DECIMAL(38, 0) AS d, [v::DECIMAL(38, 0)] AS l FROM (VALUES {values}) t(v)) TO '{file}' (FORMAT \
                 parquet, KV_METADATA {{'pintaildb.wide_integers': \
                 '[[\"UHUGEINT\",\"d\"],[\"UHUGEINT\",\"l\",\"list\",\"element\"]]'}})"
            ))
            .unwrap();
        for (column, ty) in [("d", "UHUGEINT"), ("l", "UHUGEINT[]")] {
            let sql = format!("SELECT typeof({column}), {column} FROM '{file}'");
            match connection.query(&sql) {
                Err(e) => assert!(error && e.to_string().contains("is negative"), "{sql}: {e}"),
                Ok(result) => {
                    assert!(!error, "{sql}");
                    assert_eq!(result.value(0, 0).try_to_string().unwrap(), ty);
                }
            }
        }
    }
    std::fs::remove_file(file.to_string()).unwrap();
}

/// The address of an INET keeps its bits. It is bytes also where it would fit in a decimal, so that the files of a table
/// have the same schema.
#[test]
fn addresses_come_back_as_they_were() {
    let mut connection = connection();
    connection
        .query(
            "CREATE TABLE hosts AS SELECT i, a::INET AS a, {'a': a::INET} AS s, [a::INET, NULL] AS l FROM (VALUES \
             (1, '2001:db8:85a3::8a2e:370:7334/64'), (2, '::1'), (3, '192.168.1.5/24'), (4, NULL), \
             (5, 'ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff'), (6, '3fff::1')) t(i, a)",
        )
        .unwrap();
    let file = path("inet.parquet");
    let file = file.display();
    for source in [
        "FROM hosts",
        "SELECT i, a::VARCHAR::INET AS a, {'a': a} AS s, [a, NULL] AS l FROM hosts",
        "SELECT * FROM (SELECT i, a, s, l FROM hosts ORDER BY i)",
        "FROM hosts WHERE i = 3",
    ] {
        connection
            .query(&format!("COPY ({source}) TO '{file}' (FORMAT parquet)"))
            .unwrap();
        let sql = format!("{SCHEMA}('{file}') WHERE name = 'address'");
        let bytes = ["address|FIXED_LEN_BYTE_ARRAY|16|NULL|NULL|NULL"; 3].join(" ");
        assert_eq!(rows(&mut connection, &sql), bytes, "{source}");
        let text = |from: &str| {
            format!(
                "SELECT i, a::INET::VARCHAR, s.a::INET::VARCHAR, l[1]::INET::VARCHAR, l[2] IS NULL FROM ({from}) ORDER BY i"
            )
        };
        assert_eq!(
            rows(&mut connection, &text(&format!("FROM '{file}'"))),
            rows(&mut connection, &text(source)),
            "{source}"
        );
    }
    std::fs::remove_file(file.to_string()).unwrap();
}

/// The values of a VARIANT are never stored as such numbers: small ones are BIGINTs, and others are refused.
#[test]
fn a_variant_has_no_integers_of_128_bits() {
    let mut connection = connection();
    let file = path("variant.parquet");
    let file = file.display();
    let copy =
        |value: &str| format!("COPY (SELECT ({value})::VARIANT AS v FROM range(3)) TO '{file}' (FORMAT parquet)");
    for value in ["7::HUGEINT", "7::UHUGEINT", "{'a': 7::HUGEINT, 'b': [7::UHUGEINT]}"] {
        connection.query(&copy(value)).unwrap();
        let sql = format!("SELECT DISTINCT v::VARCHAR FROM '{file}'");
        let expected = rows(&mut connection, &format!("SELECT ({value})::VARIANT::VARCHAR"));
        assert_eq!(rows(&mut connection, &sql), expected, "{value}");
        let sql = format!("SELECT count(*) FROM parquet_schema('{file}') WHERE type = 'FIXED_LEN_BYTE_ARRAY'");
        assert_eq!(rows(&mut connection, &sql), "0", "{value}");
    }
    // a column for them stays empty
    let sql = format!(
        "COPY (SELECT x::HUGEINT::VARIANT AS v FROM range(3) t(x)) TO '{file}' (FORMAT parquet, SHREDDING {{'v': 'HUGEINT'}})"
    );
    connection.query(&sql).unwrap();
    let sql = format!("SELECT v::VARCHAR FROM '{file}'");
    assert_eq!(rows(&mut connection, &sql), "0 1 2");
    let most = "170141183460469231731687303715884105727::HUGEINT";
    let error = connection.query(&copy(most)).unwrap_err().to_string();
    assert!(error.contains("out of range"), "{error}");
    let _ = std::fs::remove_file(file.to_string());
}
