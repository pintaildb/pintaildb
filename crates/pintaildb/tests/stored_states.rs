//! The states of `EXPORT_STATE` in a table: once the file is opened again, each finalizes and combines to what it did
//! before, which is the result of the aggregate over the rows.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap_or("NULL".into()))
                .collect()
        })
        .collect()
}

fn error(connection: &mut Connection, sql: &str) -> String {
    match connection.query(sql) {
        Ok(_) => panic!("{sql} succeeded"),
        Err(error) => error.to_string(),
    }
}

/// The aggregates, over a table of `g`, `i` (BIGINT), `t` (VARCHAR), `d` (DOUBLE), `b` (BIT) and `u` (UHUGEINT).
const AGGREGATES: &[&str] = &[
    "bit_and(b)",
    "bit_or(b)",
    "bit_xor(b)",
    "bit_and(u)",
    "bit_or(u)",
    "bit_xor(u)",
    "bit_xor(i)",
    "bool_or(i > 5)",
    "approx_top_k(i % 3, 2)",
    // (which of values that come equally often is given differs between an aggregate and a state)
    "approx_top_k(CASE WHEN i % 3 = 0 THEN t ELSE 'often' END, 1)",
    "approx_top_k(DATE '2020-01-01' + (i % 2)::INTEGER, 1)",
    "approx_top_k([i % 3], 2)",
    "lttb(i::DOUBLE, d, 5)",
    "lttb(d, CASE WHEN i % 7 > 0 THEN i END::FLOAT, 6 ORDER BY i DESC)",
    "list(i)",
    "list(t)",
    "list([i, NULL])",
    "list(i ORDER BY i DESC)",
    "list(t ORDER BY d DESC, i)",
    "first(t ORDER BY i DESC)",
    "last(t ORDER BY i DESC)",
    "avg(d ORDER BY i)",
    "string_agg(t, '-' ORDER BY i DESC)",
    "min(i)",
    "max(t)",
    "max([i])",
    "first(i)",
    "last(t)",
    "any_value(d)",
    "arg_min(t, i)",
    "arg_max(i, d)",
    "string_agg(t, '-')",
    "count(i)",
    "sum(i)",
    "sum(d)",
    "avg(d)",
    "median(i)",
    "quantile_disc(i, 0.3)",
    "quantile_disc(i, [0.25, 0.5])",
    "quantile_cont(d, [0.1, 0.9])",
    "approx_quantile(d, 0.5)",
    "approx_count_distinct(i)",
    "stddev(d)",
    "skewness(d)",
];

fn fill(connection: &mut Connection) {
    rows(connection, "SET threads = 1");
    rows(
        connection,
        "CREATE TABLE t AS SELECT i % 4 AS g, i, 'text number ' || (i % 5) AS t, i / 4 AS d, \
           CASE WHEN i % 4 = 3 THEN NULL ELSE (i * 37)::BIGINT::BIT END AS b, \
           CASE WHEN i % 4 = 3 THEN NULL \
                ELSE 340282366920938463463374607431768211455::UHUGEINT - i::UHUGEINT END AS u \
         FROM range(200) r(i)",
    );
}

#[test]
fn states_are_read_after_reopening() {
    let directory = std::env::temp_dir().join(format!("pintail-stored-states-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("states.db");
    let mut expected = Vec::new();
    {
        let mut c = Database::open(&path, false).unwrap().connect().unwrap();
        fill(&mut c);
        for (at, aggregate) in AGGREGATES.iter().enumerate() {
            expected.push(rows(
                &mut c,
                &format!("SELECT g, {aggregate} FROM t GROUP BY g ORDER BY g"),
            ));
            rows(
                &mut c,
                &format!("CREATE TABLE s{at} AS SELECT g, {aggregate} EXPORT_STATE AS s FROM t GROUP BY g ORDER BY g"),
            );
        }
        rows(&mut c, "CHECKPOINT");
    }
    let mut c = Database::open(&path, false).unwrap().connect().unwrap();
    rows(&mut c, "SET threads = 1");
    for (at, aggregate) in AGGREGATES.iter().enumerate() {
        let finalized = rows(&mut c, &format!("SELECT g, finalize(s) FROM s{at} ORDER BY g"));
        assert_eq!(finalized, expected[at], "{aggregate}");
        // one state is combined to itself, also with an empty one
        let alone = format!("SELECT g, finalize(combine_aggr(s)) FROM s{at} GROUP BY g ORDER BY g");
        assert_eq!(rows(&mut c, &alone), expected[at], "{aggregate}");
        let empty = format!("SELECT g, finalize(combine(s, NULL)) FROM s{at} ORDER BY g");
        assert_eq!(rows(&mut c, &empty), expected[at], "{aggregate}");
        // states of new rows go with those in the file
        let added = format!("INSERT INTO s{at} SELECT 9, {aggregate} EXPORT_STATE FROM t WHERE g = 1");
        rows(&mut c, &added);
        let new = rows(&mut c, &format!("SELECT finalize(s) FROM s{at} WHERE g = 9"));
        assert_eq!(new[0][0], expected[at][1][1], "{aggregate}");
    }
    drop(c);
    let _ = std::fs::remove_dir_all(&directory);
}

/// The states of parts of the rows combine to the state of all of them.
#[test]
fn combined_bits_and_top_values() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    fill(&mut c);
    for aggregate in &AGGREGATES[..8] {
        let whole = rows(&mut c, &format!("SELECT {aggregate} FROM t"));
        let parts = format!(
            "SELECT finalize(combine_aggr(s)) FROM (SELECT {aggregate} EXPORT_STATE AS s FROM t GROUP BY i % 7)"
        );
        assert_eq!(rows(&mut c, &parts), whole, "{aggregate}");
    }
    // 1 comes in every part and most often, though no part keeps all values
    let top = rows(
        &mut c,
        "SELECT finalize(combine_aggr(s)) FROM (SELECT approx_top_k(v, 1) EXPORT_STATE AS s \
         FROM (SELECT i % 6 AS part, CASE WHEN i % 5 < 2 THEN 1 ELSE i END AS v FROM range(6000) r(i)) GROUP BY part)",
    );
    assert_eq!(top, [["[1]"]]);
    assert!(
        error(
            &mut c,
            "SELECT bit_or(x) EXPORT_STATE FROM (VALUES ('01'::BIT), ('011'::BIT)) v(x)"
        )
        .contains("Cannot OR bit strings of different sizes")
    );
}

/// As the C++ baseline does: such a state could be stored, but not read.
#[test]
fn states_without_a_type_are_not_exported() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    fill(&mut c);
    for aggregate in [
        "max(i, 2)",
        "min(i, 2)",
        "arg_max(i, d, 2)",
        "sum(i::BIGNUM)",
        "mode(i)",
    ] {
        let message = error(&mut c, &format!("SELECT {aggregate} EXPORT_STATE FROM t"));
        assert!(
            message.contains("does not have a state type callback defined - cannot export state"),
            "{aggregate}: {message}"
        );
    }
}

/// The sketches of many parts are merged as they are read, on several threads and with multiplicities too.
#[test]
fn merged_sketches() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    rows(
        &mut c,
        "CREATE TABLE s AS SELECT i % 3 AS g, i % 3000 AS part, approx_count_distinct(i % 5000) EXPORT_STATE AS s \
         FROM range(60000) r(i) GROUP BY ALL",
    );
    rows(&mut c, "INSERT INTO s VALUES (0, -1, NULL), (7, -1, NULL)");
    let expected = "SELECT i % 3 AS g, approx_count_distinct(i % 5000) FROM range(60000) r(i) GROUP BY g \
                    UNION ALL SELECT 7, 0 ORDER BY 1";
    for threads in [1, 4] {
        rows(&mut c, &format!("SET threads = {threads}"));
        let expected = rows(&mut c, expected);
        for combined in ["combine_aggr(s)", "combine_aggr(s, 1 + part % 3)"] {
            // (a multiplicity of 1 + -1 % 3 = 0 leaves the state out)
            let sql = format!("SELECT g, finalize({combined}) FROM s GROUP BY g ORDER BY g");
            assert_eq!(rows(&mut c, &sql), expected, "{combined} on {threads} threads");
        }
    }
    assert!(error(&mut c, "SELECT combine_aggr(s, -1) FROM s").contains("multiplicity must be non-negative"));
    let invalid = "SELECT finalize(combine_aggr(to_aggregate_state({'precision': 9::UTINYINT, \
                   'registers': []::UTINYINT[]}, 'approx_count_distinct', ['ANY'])))";
    assert!(error(&mut c, invalid).contains("expected precision"));
}

/// Aggregates that compare by a collation, or by the key a type has, over the table `w` of [`fill_words`].
const COLLATED: &[&str] = &[
    "min(x COLLATE NOCASE)",
    "max(x COLLATE NOCASE)",
    "min(x COLLATE NOACCENT)",
    "max(x COLLATE NOCASE.NOACCENT)",
    "max([x COLLATE NOCASE])",
    "min({'a': x COLLATE NOCASE})",
    "min(v)",
    "max(v)",
    "max([v])",
    "min(b)",
    "max(z)",
    "arg_min(i, x COLLATE NOCASE)",
    "arg_max(i, v)",
    "arg_max(i, z)",
    "first(x ORDER BY x COLLATE NOCASE)",
    "last(i ORDER BY v NULLS FIRST)",
    "list(x ORDER BY x COLLATE NOCASE DESC, i)",
    "max(x COLLATE NOCASE ORDER BY i)",
];

/// Words whose order depends on the collation, all different in every one, and VARIANTs of numbers and texts.
fn fill_words(connection: &mut Connection) {
    rows(
        connection,
        "CREATE TABLE w AS SELECT i % 3 AS g, i, \
           CASE WHEN i % 11 = 0 THEN NULL \
                ELSE (CASE WHEN i % 2 = 0 THEN 'B' WHEN i % 5 = 0 THEN 'é' ELSE 'a' END) || (i * 7919 % 10007) END AS x, \
           CASE WHEN i % 13 = 0 THEN NULL WHEN i % 4 = 0 THEN x::VARIANT ELSE (i * 7919 % 10007)::VARIANT END AS v, \
           ((i * 7919) % 10007)::BIGINT::BIT AS b, \
           ('10:00:00.' || lpad((i * 7919 % 10007)::VARCHAR, 6, '0') || CASE WHEN i % 2 = 0 THEN '+02' ELSE '-03' END)::TIMETZ \
             AS z \
         FROM range(6000) r(i)",
    );
}

#[test]
fn collated_states_give_what_the_aggregate_gives() {
    let directory = std::env::temp_dir().join(format!("pintail-collated-states-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("states.db");
    let mut expected = Vec::new();
    {
        let mut c = Database::open(&path, false).unwrap().connect().unwrap();
        fill_words(&mut c);
        for (at, aggregate) in COLLATED.iter().enumerate() {
            let grouped = format!("SELECT g, {aggregate} FROM w GROUP BY g ORDER BY g");
            rows(&mut c, "SET threads = 1");
            expected.push(rows(&mut c, &grouped));
            for threads in [1, 4] {
                rows(&mut c, &format!("SET threads = {threads}"));
                assert_eq!(rows(&mut c, &grouped), expected[at], "{aggregate} on {threads} threads");
                let exported = format!(
                    "SELECT g, finalize(s) FROM (SELECT g, {aggregate} EXPORT_STATE AS s FROM w GROUP BY g) ORDER BY g"
                );
                assert_eq!(
                    rows(&mut c, &exported),
                    expected[at],
                    "{aggregate} on {threads} threads"
                );
                let combined = format!(
                    "SELECT g, finalize(combine_aggr(s)) \
                     FROM (SELECT g, {aggregate} EXPORT_STATE AS s FROM w GROUP BY g, i % 50) GROUP BY g ORDER BY g"
                );
                assert_eq!(
                    rows(&mut c, &combined),
                    expected[at],
                    "{aggregate} on {threads} threads"
                );
            }
            rows(
                &mut c,
                &format!(
                    "CREATE TABLE s{at} AS SELECT g, i % 2 AS part, {aggregate} EXPORT_STATE AS s FROM w GROUP BY ALL"
                ),
            );
        }
        rows(&mut c, "CHECKPOINT");
    }
    let mut c = Database::open(&path, false).unwrap().connect().unwrap();
    for (at, aggregate) in COLLATED.iter().enumerate() {
        let combined = format!("SELECT g, finalize(combine_aggr(s)) FROM s{at} GROUP BY g ORDER BY g");
        assert_eq!(rows(&mut c, &combined), expected[at], "{aggregate}");
        // a state from the file with a new one
        let mixed = format!(
            "SELECT s.g, finalize(combine(s.s, n.s)) FROM s{at} s \
             JOIN (SELECT g, {aggregate} EXPORT_STATE AS s FROM w WHERE i % 2 = 1 GROUP BY g) n USING (g) \
             WHERE part = 0 ORDER BY s.g"
        );
        assert_eq!(rows(&mut c, &mixed), expected[at], "{aggregate}");
    }
    drop(c);
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn collated_states_have_their_key() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    rows(&mut c, "CREATE TABLE t AS FROM (VALUES ('B'), ('a'), ('Z')) v(x)");
    let both = "SELECT min(x COLLATE NOCASE), finalize(min(x COLLATE NOCASE) EXPORT_STATE) FROM t";
    assert_eq!(rows(&mut c, both), [["a", "a"]]);
    let state = "SELECT (max(x COLLATE NOCASE) EXPORT_STATE)::VARCHAR FROM t";
    assert_eq!(rows(&mut c, state), [["{'arg': Z, 'by': z}"]]);
    // the result keeps its collation
    let result = "SELECT finalize(max(x COLLATE NOCASE) EXPORT_STATE) = 'z' FROM t";
    assert_eq!(rows(&mut c, result), [["true"]]);
    // the types are those of the C++ baseline
    for (aggregate, signature) in [
        ("max(x::VARIANT)", "get_type(NULL::VARIANT), get_type(NULL::BLOB)"),
        (
            "max(x COLLATE NOCASE)",
            "get_type(NULL::VARCHAR COLLATE NOCASE), get_type(NULL::VARCHAR COLLATE NOCASE)",
        ),
        ("max(ascii(x)::BIT)", "'BIT', 'BLOB'"),
    ] {
        let same = format!(
            "SELECT get_type(s) = get_type(to_aggregate_state(s, 'arg_max', [{signature}])) \
             FROM (SELECT {aggregate} EXPORT_STATE AS s FROM t)"
        );
        assert_eq!(rows(&mut c, &same), [["true"]], "{aggregate}");
    }
    for (value, signature) in [
        ("'x'", "get_type(NULL::VARCHAR COLLATE NOCASE)"),
        ("'x'::VARIANT", "get_type(NULL::VARIANT)"),
    ] {
        let sql = format!("SELECT to_aggregate_state({value}, 'min', [{signature}])");
        assert!(error(&mut c, &sql).contains("Type mismatch for exported aggregate min"));
    }
    // a state with a key is not stored as the text of one without
    rows(&mut c, "CREATE TABLE s AS SELECT min(x) EXPORT_STATE AS s FROM t");
    let mixed = error(&mut c, "INSERT INTO s SELECT min(x COLLATE NOCASE) EXPORT_STATE FROM t");
    assert!(
        mixed.contains("Cannot cast a state of \"arg_min\" to one of \"min\""),
        "{mixed}"
    );
    rows(&mut c, "SET default_collation = 'nocase'");
    let default = "SELECT min(x), finalize(min(x) EXPORT_STATE) FROM t";
    assert_eq!(rows(&mut c, default), [["a", "a"]]);
}

/// The keys version 2.0.1 of the C++ baseline gives numbers in VARIANTs differ from those of later versions.
#[test]
fn variant_keys_of_2_0_1_combine_with_new_ones() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    // 7919 as that version keeps it, in a VARIANT and in a list of them
    let key = r"'\x02\x02\x80\x00\x00\x00\x00\x00\x00\x03\x08\x0A\x02\x0A\x00'::BLOB";
    for (value, key, new) in [
        ("7919::VARIANT", key.to_string(), "4::VARIANT"),
        ("[7919::VARIANT]", format!("[{key}]"), "[4::VARIANT]"),
        ("{'a': 7919::VARIANT}", format!("{{'a': {key}}}"), "{'a': 4::VARIANT}"),
    ] {
        for (name, expected) in [("min", new), ("max", value)] {
            let sql = format!(
                "SELECT finalize(combine(old, new)) = {expected}, finalize(combine(new, old)) = {expected}, \
                   (SELECT finalize(combine_aggr(s)) FROM (SELECT old AS s UNION ALL SELECT new)) = {expected} \
                 FROM (SELECT to_aggregate_state({{'arg': {value}, 'by': {key}}}, 'arg_{name}', \
                                [get_type({value}), get_type({key})]) AS old, \
                              {name}({new}) EXPORT_STATE AS new)"
            );
            assert_eq!(rows(&mut c, &sql), [["true", "true", "true"]], "{name} of {value}");
        }
    }
}
