//! Inner joins on one text key, unique in the build side or not, give the rows that the same join on an integer gives:
//! of texts of every length a key is kept in another way for, with NULLs, and with probe rows that match nothing.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

#[test]
fn a_join_on_a_text_is_one_on_the_number_in_it() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // the text of a number: of 1 to 7 bytes, up to 12, up to 31, longer, and the empty one
    let text = "CASE i % 5 WHEN 0 THEN i::VARCHAR WHEN 1 THEN 'abcdefg' || i WHEN 2 THEN 'a text of some length ' || i \
                WHEN 3 THEN repeat('long ', 8) || i ELSE CASE WHEN i = 4 THEN '' ELSE i || chr(0) END END";
    for (build, copies) in [(6, 1), (700, 1), (700, 3), (90_000, 1)] {
        for sql in [
            "DROP TABLE IF EXISTS build".to_string(),
            "DROP TABLE IF EXISTS probe".to_string(),
            format!(
                "CREATE TABLE build AS SELECT CASE WHEN i % 13 <> 6 THEN i END AS n, \
                 CASE WHEN i % 13 <> 6 THEN {text} END AS s, i * 7 AS v FROM range({build}) r(i), range({copies})"
            ),
            // a third more numbers than the build side has
            format!(
                "CREATE TABLE probe AS SELECT CASE WHEN j % 17 <> 3 THEN i END AS n, \
                 CASE WHEN j % 17 <> 3 THEN {text} END AS s, j \
                 FROM (SELECT j, (j * 7919) % ({build} + {build} // 3) AS i FROM range(30000) r(j))"
            ),
        ] {
            connection.query(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        for filter in ["true", "p.j % 3 = 1", "p.n < 6"] {
            let joined = |key: &str| {
                format!(
                    "SELECT p.j, p.n, b.v FROM probe p JOIN build b ON p.{key} = b.{key} WHERE {filter} ORDER BY ALL"
                )
            };
            let by_number = rows(&mut connection, &joined("n"));
            assert!(!by_number.is_empty());
            let by_text = rows(&mut connection, &joined("s"));
            assert!(by_text == by_number, "{build} build rows, {copies} of each, {filter}");
        }
        // every probe row has one, so that its columns stay as they are, and the key is an expression
        let sql = "SELECT count(*), sum(b.v), sum(j) FROM (SELECT j, j % 6 AS i FROM range(10000) r(j)) p \
                   JOIN (SELECT 'k' || n AS k, v FROM (SELECT DISTINCT n, v FROM build) WHERE n < 6) b ON 'k' || p.i = b.k";
        assert_eq!(rows(&mut connection, sql), ["10000|174972|49995000"]);
    }
}

/// Short texts of one length are numbers close together, which are looked up in an array: digits alone, beside probe
/// rows of other lengths, NULLs and none of the build side.
#[test]
fn texts_close_together_find_their_rows() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    for sql in [
        "CREATE TABLE build AS SELECT i::VARCHAR AS s, i * 7 AS v FROM range(8) r(i)",
        "CREATE TABLE probe AS SELECT CASE j % 4 WHEN 0 THEN NULL WHEN 1 THEN (j % 10)::VARCHAR \
         WHEN 2 THEN 'a longer text ' || j ELSE (j % 10)::VARCHAR || 'x' END AS s, j FROM range(4000) r(j)",
    ] {
        connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    // of 1000 odd digits in turn, those but 9
    let sql = "SELECT count(*), sum(b.v), count(DISTINCT b.s) FROM probe p JOIN build b ON p.s = b.s";
    assert_eq!(rows(&mut connection, sql), ["800|22400|4"]);
}
