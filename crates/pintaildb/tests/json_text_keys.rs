//! JSON subscripts by a text key; `lower`, `upper`, ILIKE and NOCASE character by character.

use pintaildb::{Connection, Database};

fn connect() -> Connection {
    Database::open_in_memory().unwrap().connect().unwrap()
}

fn run(conn: &mut Connection, sql: &str) {
    conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// The first value of the result as text.
fn one(conn: &mut Connection, sql: &str) -> String {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

#[test]
fn json_subscripts_are_names_or_places_and_no_paths() {
    let mut conn = connect();
    run(&mut conn, "CREATE TABLE j(id INTEGER, doc JSON, key VARCHAR)");
    run(
        &mut conn,
        "INSERT INTO j VALUES (1, '[7,8]', '1'), (2, '[7,8]', '$[1]'), (3, '{\"0\":\"k\"}', NULL), (4, '{\"0\":\"k\"}', '0'),
         (5, '{\"x\":\"path\",\"$.x\":\"literal\"}', '$.x'), (6, NULL, '0'), (7, '{\"\":1}', ''), (8, '42', '0')",
    );
    let sql = "SELECT string_agg(coalesce(doc[key]::VARCHAR, '-'), ' ' ORDER BY id) FROM j";
    assert_eq!(one(&mut conn, sql), "8 - - \"k\" \"literal\" - 1 -");
    assert_eq!(one(&mut conn, "SELECT ('{\"\":1}'::JSON)['']::VARCHAR"), "1");
    assert_eq!(one(&mut conn, "SELECT ('{\"a\":1}'::JSON)['a']::VARCHAR"), "1");
}

#[test]
fn keys_that_read_as_numbers_and_lower() {
    let mut conn = connect();
    for (expression, value) in [
        ("lower(chr(304)) = 'i'", "true"),
        ("lower('ABC ÄΣ')", "abc äσ"),
        (
            "('{\"01\":\"padded\",\"1\":\"other\"}'::JSON)['01']::VARCHAR",
            "\"padded\"",
        ),
        (
            "('{\"01\":\"padded\",\"1\":\"other\"}'::JSON)['1']::VARCHAR",
            "\"other\"",
        ),
        ("('[10, 20]'::JSON)['1']::VARCHAR", "20"),
        ("('[10, 20]'::JSON)[1]::VARCHAR", "20"),
    ] {
        assert_eq!(one(&mut conn, &format!("SELECT {expression}")), value, "{expression}");
    }
}

/// Views and indexes with such subscripts mean the same after the file is opened again.
#[test]
fn saved_json_subscripts() {
    let dir = std::env::temp_dir().join(format!("pintaildb-json-text-keys-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("keys.db");
    let queries = [
        "SELECT x::VARCHAR FROM v",
        "SELECT count(*) FROM j WHERE doc['01']::VARCHAR = '\"padded\"'",
    ];
    let check = |conn: &mut Connection| {
        assert_eq!(one(conn, queries[0]), "\"padded\"");
        assert_eq!(one(conn, queries[1]), "1");
        assert_eq!(one(conn, "SELECT count(*) FROM j WHERE lower(s) = 'i'"), "1");
    };
    {
        let mut conn = Database::open(&path, false).unwrap().connect().unwrap();
        run(
            &mut conn,
            "CREATE TABLE j AS SELECT '{\"01\":\"padded\"}'::JSON AS doc, chr(304) AS s",
        );
        run(&mut conn, "CREATE VIEW v AS SELECT doc['01'] AS x FROM j");
        run(&mut conn, "CREATE INDEX i1 ON j ((doc['01']::VARCHAR))");
        run(&mut conn, "CREATE INDEX i2 ON j ((lower(s)))");
        check(&mut conn);
        run(&mut conn, "CHECKPOINT");
    }
    check(&mut Database::open(&path, false).unwrap().connect().unwrap());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn upper_ilike_and_nocase_follow_the_same_letters() {
    let mut conn = connect();
    for (expression, value) in [
        ("upper('straße ŉ ﬁ ǆ')", "STRAẞE ŉ ﬁ Ǆ"),
        ("chr(304) ILIKE 'i'", "true"),
        ("'i' ILIKE chr(304)", "true"),
        ("(chr(304) || 'x') ILIKE '_x'", "true"),
        ("'ΑΣ' ILIKE 'ας'", "false"),
        ("'ΑΣ' ILIKE 'ασ'", "true"),
        ("'ΑΣ' NOT ILIKE 'ασ'", "false"),
        ("'ΑΣ%' ILIKE 'ασ$%' ESCAPE '$'", "true"),
        ("'ΑΣ%' NOT ILIKE 'ασ$%' ESCAPE '$'", "false"),
        ("chr(304) = 'i' COLLATE NOCASE", "true"),
        ("'ΑΣ' = 'ασ' COLLATE NOCASE", "true"),
        ("'ΑΣ' = 'ας' COLLATE NOCASE", "false"),
    ] {
        assert_eq!(one(&mut conn, &format!("SELECT {expression}")), value, "{expression}");
    }
}

/// Texts with NOCASE in a table: groups, DISTINCT, joins, order, keys, and filters that skip row groups.
#[test]
fn nocase_and_ilike_over_a_saved_table() {
    let dir = std::env::temp_dir().join(format!("pintaildb-nocase-letters-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("letters.db");
    {
        let mut conn = Database::open(&path, false).unwrap().connect().unwrap();
        run(&mut conn, "CREATE TABLE t(s VARCHAR COLLATE NOCASE)");
        run(
            &mut conn,
            "INSERT INTO t VALUES (chr(304)), ('i'), ('I'), ('ΑΣ'), ('ασ'), ('j')",
        );
        run(&mut conn, "CREATE TABLE k(s VARCHAR COLLATE NOCASE PRIMARY KEY)");
        run(&mut conn, "INSERT INTO k VALUES (chr(304)), ('ΑΣ')");
        // sorted, so that each row group holds few first letters
        run(
            &mut conn,
            "CREATE TABLE big AS SELECT s FROM (SELECT 'a' || lpad(i::VARCHAR, 6, '0') AS s FROM range(300000) r(i)
             UNION ALL SELECT chr(304) || i FROM range(3) r(i) UNION ALL SELECT chr(8490) || i FROM range(4) r(i)
             UNION ALL SELECT 'z' || lpad(i::VARCHAR, 6, '0') FROM range(300000) r(i)) ORDER BY s",
        );
        run(&mut conn, "CHECKPOINT");
    }
    let mut conn = Database::open(&path, false).unwrap().connect().unwrap();
    for (sql, value) in [
        (
            "SELECT string_agg(n::VARCHAR, ' ' ORDER BY n) FROM (SELECT count(*) n FROM t GROUP BY s)",
            "1 2 3",
        ),
        ("SELECT count(*) FROM (SELECT DISTINCT s FROM t)", "3"),
        ("SELECT count(*) FROM t a JOIN t b ON a.s = b.s", "14"),
        ("SELECT string_agg(lower(s), ' ' ORDER BY s) FROM t", "i i i j ασ ασ"),
        ("SELECT count(*) FROM k WHERE s = 'i'", "1"),
        ("SELECT count(*) FROM big WHERE s ILIKE 'i%'", "3"),
        ("SELECT count(*) FROM big WHERE s ILIKE 'k%'", "4"),
        ("SELECT count(*) FROM big WHERE lower(s) = 'i1'", "1"),
    ] {
        assert_eq!(one(&mut conn, sql), value, "{sql}");
    }
    // a key compares the texts as they are, without the collation, as in the C++ baseline
    run(&mut conn, "INSERT INTO k VALUES ('i')");
    assert_eq!(one(&mut conn, "SELECT count(*) FROM k WHERE s = 'i'"), "2");
    drop(conn);
    std::fs::remove_dir_all(&dir).unwrap();
}
