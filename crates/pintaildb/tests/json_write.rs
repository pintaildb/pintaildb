//! The rows of a JSON file are written from typed columns: each line is what `to_json` makes of its row.

use pintaildb::{Connection, Database};

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// Writes `rows` to a file, and checks each line of it with the JSON of the row.
fn check(connection: &mut Connection, name: &str, rows: &str) {
    run(connection, &format!("CREATE OR REPLACE TABLE rows AS {rows}"));
    let result = connection.query("SELECT to_json(rows)::VARCHAR FROM rows").unwrap();
    let expected: Vec<String> = (0..result.row_count())
        .map(|row| result.value(0, row).try_to_string().unwrap())
        .collect();
    let path = std::env::temp_dir().join(format!("pintail-json-write-{name}-{}.json", std::process::id()));
    for threads in [1, 8] {
        run(connection, &format!("SET threads = {threads}"));
        run(connection, &format!("COPY rows TO '{}' (FORMAT json)", path.display()));
        let written = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), expected.len(), "{name}");
        for (line, expected) in lines.iter().zip(&expected) {
            assert_eq!(line, expected, "{name}");
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn lines_are_the_json_of_their_rows() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    check(
        &mut connection,
        "numbers",
        "SELECT i, i::TINYINT AS t, -i::SMALLINT AS s, i::INTEGER AS n, i::HUGEINT * 99999999999999999 * i AS h,
         i::UTINYINT AS u1, i::USMALLINT AS u2, i::UINTEGER AS u4, hash(i) AS u8, hash(i)::UHUGEINT * i AS u16,
         (i / 3)::FLOAT AS f, i / 7 AS d, i / 100 AS d2, -i / 1e9 AS d3, i * 1e15 AS d4,
         (i / 8)::DECIMAL(4, 2) AS c4, (i / 8)::DECIMAL(15, 3) AS c15, (i / 8)::DECIMAL(18, 3) AS c18,
         (i / 8)::DECIMAL(38, 9) AS c38, i % 2 = 0 AS b, CASE WHEN i % 3 = 0 THEN i END AS missing
         FROM range(100) r(i)",
    );
    check(
        &mut connection,
        "text",
        "SELECT chr((i + 1)::INTEGER) AS c, 'a\"b\\c' || chr((i % 31 + 1)::INTEGER) || 'é 漢' AS \"na\"\"me\\\",
         ('v' || (i % 2))::ENUM('v0', 'v1') AS e, date '2000-01-01' + i::INTEGER AS d,
         timestamp '2000-01-01 00:00:00.5' + to_seconds(i) AS t, 'infinity'::DATE AS di, '-infinity'::TIMESTAMP AS ti,
         '{\"a\" :  [1, 2.50] }'::JSON AS j, interval 1 day AS iv, time '01:02:03' AS tm, 'x'::BLOB AS bl
         FROM range(200) r(i)",
    );
    // over several vectors, with NULLs at every level
    check(
        &mut connection,
        "nested",
        "SELECT i, CASE WHEN i % 5 != 0 THEN [i, NULL, i + 1] END AS l, []::INTEGER[] AS none,
         CASE WHEN i % 7 != 0 THEN {'a': i, 'b': [{'c\"': 'x' || i}, NULL], 'd': NULL::DATE} END AS s,
         array_value(i, NULL, 3) AS a, array_value([i], NULL) AS al, MAP {'k' || i: [i]} AS m, [[], [[i]], NULL] AS ll
         FROM range(5000) r(i)",
    );
    // vectors that are constants, or select from others
    check(
        &mut connection,
        "selected",
        "SELECT * FROM (SELECT 1 AS one, [1, 2] AS l, {'x': 'y'} AS s, i, [i] AS li FROM range(9000) r(i)) WHERE i % 3 = 1",
    );
}

/// The formats of a COPY reach the dates and timestamps inside others too; an infinite one has no fields to format.
#[test]
fn formats_of_dates_and_timestamps() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    run(
        &mut connection,
        "CREATE TABLE stamps AS SELECT d, t::TIMESTAMP AS us, t::TIMESTAMP::TIMESTAMP_S AS s, t::TIMESTAMP::TIMESTAMP_MS AS ms, t AS ns,
         t::TIMESTAMP::TIMESTAMPTZ AS tz
         FROM (VALUES (DATE '2024-02-03', TIMESTAMP_NS '2024-02-03 04:05:06.123456789'), ('infinity', 'infinity'),
         ('-infinity', '-infinity'), (NULL, NULL)) v(d, t)",
    );
    let columns = "d, us, s, ms, ns, tz, [s] AS l, {'a': d, 'b': ms} AS st, union_value(k := d) AS u,
         CASE WHEN d IS NOT NULL THEN MAP {d: tz} END AS m, CASE WHEN d IS NOT NULL THEN MAP {s: [ns]} END AS n";
    let path = std::env::temp_dir().join(format!("pintail-json-formats-{}.json", std::process::id()));
    let mut lines = |query: &str, format: &str| -> Vec<String> {
        let formats = "DATEFORMAT '%d.%m.%Y', TIMESTAMPFORMAT '%H:%M:%S.%n%Z'";
        run(
            &mut connection,
            &format!("COPY ({query}) TO '{}' (FORMAT {format}, {formats})", path.display()),
        );
        let written = std::fs::read_to_string(&path).unwrap();
        written.lines().map(str::to_string).collect()
    };
    let infinite = |text: &str| {
        let all = r#""d":"X","us":"X","s":"X","ms":"X","ns":"X","tz":"X","l":["X"],"st":{"a":"X","b":"X"},"u":{"k":"X"},"m":{"X":"X"},"n":{"X":["X"]}"#;
        all.replace('X', text)
    };
    let expected = [
        [
            r#""d":"03.02.2024","us":"04:05:06.123457000","s":"04:05:06.000000000","ms":"04:05:06.123000000","#,
            r#""ns":"04:05:06.123456789","tz":"04:05:06.123457000UTC","l":["04:05:06.000000000"],"#,
            r#""st":{"a":"03.02.2024","b":"04:05:06.123000000"},"u":{"k":"03.02.2024"},"#,
            r#""m":{"03.02.2024":"04:05:06.123457000UTC"},"n":{"04:05:06.000000000":["04:05:06.123456789"]}"#,
        ]
        .concat(),
        infinite("infinity"),
        infinite("-infinity"),
        [
            r#""d":null,"us":null,"s":null,"ms":null,"ns":null,"tz":null,"l":[null],"#,
            r#""st":{"a":null,"b":null},"u":{"k":null},"m":null,"n":null"#,
        ]
        .concat(),
    ];
    let json: Vec<String> = expected.iter().map(|row| format!("{{{row}}}")).collect();
    assert_eq!(lines(&format!("SELECT {columns} FROM stamps"), "json"), json);

    // the properties of GeoJSON are written the same way, and a geometry in them is GeoJSON, in a MAP too
    let point = r#"{"type":"Point","coordinates":[1.0,2.0]}"#;
    let geojson: Vec<String> = expected
        .iter()
        .map(|row| {
            let properties = format!(r#"{row},"g":{{"1":{point}}}"#);
            format!(r#"{{"type":"Feature","geometry":{point},"properties":{{{properties}}}}}"#)
        })
        .collect();
    let geometry = "'POINT(1 2)'::GEOMETRY";
    let query = format!("SELECT {columns}, MAP {{1: {geometry}}} AS g, {geometry} AS geom FROM stamps");
    assert_eq!(lines(&query, "geojsonl, GEOMETRY_COLUMN 'geom'"), geojson);
    std::fs::remove_file(path).unwrap();
}

/// With `icu`, a TIMESTAMPTZ is formatted in the session's time zone, in JSON and in GeoJSON.
#[test]
fn formats_are_in_the_time_zone_of_the_session() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    run(&mut connection, "LOAD icu");
    run(&mut connection, "SET TimeZone = 'America/New_York'");
    let query = "SELECT TIMESTAMPTZ '2024-02-03 04:05:06+00' AS tz, MAP {TIMESTAMPTZ '2024-07-03 04:05:06+00': 1} AS m,
         'infinity'::TIMESTAMPTZ AS i";
    let row =
        r#"{"tz":"02.02. 23:05 -05 America/New_York","m":{"03.07. 00:05 -04 America/New_York":1},"i":"infinity"}"#;
    let path = std::env::temp_dir().join(format!("pintail-json-zone-{}.json", std::process::id()));
    let mut written = |query: &str, format: &str| {
        run(
            &mut connection,
            &format!(
                "COPY ({query}) TO '{}' (FORMAT {format}, TIMESTAMPFORMAT '%d.%m. %H:%M %z %Z')",
                path.display()
            ),
        );
        std::fs::read_to_string(&path).unwrap()
    };
    assert_eq!(written(query, "json"), format!("{row}\n"));
    let feature =
        format!(r#"{{"type":"Feature","geometry":{{"type":"Point","coordinates":[1.0,2.0]}},"properties":{row}}}"#);
    let query = format!("{query}, 'POINT(1 2)'::GEOMETRY AS geom");
    assert_eq!(
        written(&query, "geojsonl, GEOMETRY_COLUMN 'geom'"),
        format!("{feature}\n")
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_decimal_without_integer_digits_starts_with_a_zero() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let rows = "SELECT x, [x] AS l FROM (VALUES ('0.5'::DECIMAL(18, 18)), ('-0.25'), (NULL)) t(x)";
    check(&mut connection, "decimals", rows);
    let sql = "SELECT count(*) FROM rows WHERE NOT json_valid(to_json(l)::VARCHAR)";
    let result = connection.query(sql).unwrap();
    assert_eq!(result.value(0, 0).try_to_string().unwrap(), "0");
    let sql = "SELECT list(to_json(x)), json_valid(to_json(list(x))::VARCHAR) FROM (
                 VALUES ('0.5'::DECIMAL(3, 3)), ('-0.5'::DECIMAL(3, 3))) t(x)";
    let result = connection.query(sql).unwrap();
    assert_eq!(result.value(0, 0).try_to_string().unwrap(), "[0.5, -0.5]");
    assert_eq!(result.value(1, 0).try_to_string().unwrap(), "true");
}
