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
