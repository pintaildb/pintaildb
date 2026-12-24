//! IN, NOT IN and EXISTS against a few keys (integers far apart, or strings of up to 7 bytes) are joins whose probe
//! rows only look up whether their key is one of the build keys. They must give the rows the data has: a row's
//! key is in the list or not, NULL keys and NULLs in the list as SQL has them, and strings longer than 7 bytes never
//! equal to a short one. The expected rows are worked out here from the formulas that fill the table.

use pintaildb::{Connection, Database};

const ROWS: i64 = 20_000;

fn single(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!((result.row_count(), result.column_count()), (1, 1), "{sql}");
    result.value(0, 0).try_to_string().unwrap_or_else(|_| "NULL".into())
}

/// `code` of row `i`: two digits, NULL for every 13th row, and a long string for every 17th.
fn code(i: i64) -> Option<String> {
    if i % 13 == 0 {
        None
    } else if i % 17 == 0 {
        Some(format!("{:02}-and-more", i % 50))
    } else {
        Some(format!("{:02}", i % 50))
    }
}

/// `n` of row `i`: values a billion apart, NULL for every 19th row.
fn number(i: i64) -> Option<i64> {
    (i % 19 != 0).then_some((i % 40) * 1_000_000_000)
}

fn table() -> Connection {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "CREATE TABLE t AS SELECT i, \
             CASE WHEN i % 13 = 0 THEN NULL \
                  WHEN i % 17 = 0 THEN lpad((i % 50)::VARCHAR, 2, '0') || '-and-more' \
                  ELSE lpad((i % 50)::VARCHAR, 2, '0') END AS code, \
             CASE WHEN i % 19 = 0 THEN NULL ELSE (i % 40) * 1000000000 END AS n \
             FROM range({ROWS}) r(i)"
        ))
        .unwrap();
    connection
}

#[test]
fn few_string_keys() {
    let mut connection = table();
    let list = ["13", "31", "23", "29", "30", "18", "17"];
    let in_list = |c: &Option<String>| c.as_deref().is_some_and(|c| list.contains(&c));
    let codes: Vec<Option<String>> = (0..ROWS).map(code).collect();
    let quoted = list.iter().map(|c| format!("'{c}'")).collect::<Vec<_>>().join(", ");

    let expected = codes.iter().filter(|c| in_list(c)).count();
    let sql = format!("SELECT count(*) FROM t WHERE code IN ({quoted})");
    assert_eq!(single(&mut connection, &sql), expected.to_string(), "{sql}");

    let expected = codes.iter().filter(|c| c.is_some() && !in_list(c)).count();
    let sql = format!("SELECT count(*) FROM t WHERE code NOT IN ({quoted})");
    assert_eq!(single(&mut connection, &sql), expected.to_string(), "{sql}");

    // a substring of a long string may be in the list, the long string itself never is
    let expected = codes
        .iter()
        .filter(|c| c.as_deref().is_some_and(|c| list.contains(&&c[..2])))
        .count();
    let sql = format!("SELECT count(*) FROM t WHERE substring(code, 1, 2) IN ({quoted})");
    assert_eq!(single(&mut connection, &sql), expected.to_string(), "{sql}");

    // a NULL in the list: NOT IN is true for no row
    let sql = format!("SELECT count(*) FROM t WHERE code NOT IN ({quoted}, NULL)");
    assert_eq!(single(&mut connection, &sql), "0", "{sql}");

    // the marks themselves: true, false, or NULL for a NULL key
    let (mut yes, mut no) = (0, 0);
    for c in &codes {
        match c {
            Some(_) if in_list(c) => yes += 1,
            Some(_) => no += 1,
            None => {}
        }
    }
    let sql = format!(
        "SELECT count(*) FILTER (WHERE m) || ' ' || count(*) FILTER (WHERE NOT m) || ' ' || count(*) FILTER (WHERE m IS NULL) \
         FROM (SELECT code IN ({quoted}) AS m FROM t)"
    );
    let nulls = codes.iter().filter(|c| c.is_none()).count();
    assert_eq!(single(&mut connection, &sql), format!("{yes} {no} {nulls}"), "{sql}");
}

#[test]
fn few_integer_keys_far_apart() {
    let mut connection = table();
    let list: Vec<i64> = [3, 7, 11, 39].iter().map(|v| v * 1_000_000_000).collect();
    let numbers: Vec<Option<i64>> = (0..ROWS).map(number).collect();
    let joined = list.iter().map(i64::to_string).collect::<Vec<_>>().join(", ");

    let expected = numbers.iter().filter(|n| n.is_some_and(|n| list.contains(&n))).count();
    let sql = format!("SELECT count(*) FROM t WHERE n IN ({joined})");
    assert_eq!(single(&mut connection, &sql), expected.to_string(), "{sql}");

    let expected = numbers.iter().filter(|n| n.is_some_and(|n| !list.contains(&n))).count();
    let sql = format!("SELECT count(*) FROM t WHERE n NOT IN ({joined})");
    assert_eq!(single(&mut connection, &sql), expected.to_string(), "{sql}");

    // a semi and an anti join against a table of the few keys
    connection
        .query(&format!("CREATE TABLE few AS SELECT unnest([{joined}]) AS k"))
        .unwrap();
    let expected = numbers.iter().filter(|n| n.is_some_and(|n| list.contains(&n))).count();
    let sql = "SELECT count(*) FROM t WHERE EXISTS (SELECT 1 FROM few WHERE k = n)";
    assert_eq!(single(&mut connection, sql), expected.to_string(), "{sql}");
    let expected = numbers.iter().filter(|n| !n.is_some_and(|n| list.contains(&n))).count();
    let sql = "SELECT count(*) FROM t WHERE NOT EXISTS (SELECT 1 FROM few WHERE k = n)";
    assert_eq!(single(&mut connection, sql), expected.to_string(), "{sql}");
}

/// More keys than fit the lookup, and as many as do, far apart: both ways of the join give the same rows.
#[test]
fn many_integer_keys_far_apart() {
    let mut connection = table();
    connection
        .query("CREATE TABLE wide AS SELECT CASE WHEN i % 19 = 0 THEN NULL ELSE i * 1000000007 END AS n FROM range(60000) r(i)")
        .unwrap();
    for keys in [17, 1000, 16_384, 16_385, 40_000] {
        // every other key is one that no row has
        connection
            .query(&format!(
                "CREATE OR REPLACE TABLE listed AS SELECT i * 1000000007 + (i % 2) AS k FROM range({keys}) r(i)"
            ))
            .unwrap();
        let expected = (0..keys).filter(|i| i % 2 == 0 && i % 19 != 0).count();
        let sql = "SELECT count(*) FROM wide WHERE n IN (FROM listed)";
        assert_eq!(single(&mut connection, sql), expected.to_string(), "{keys} keys");
        let valid = (0..60_000).filter(|i| i % 19 != 0).count();
        let sql = "SELECT count(*) FROM wide WHERE n NOT IN (FROM listed)";
        assert_eq!(
            single(&mut connection, sql),
            (valid - expected).to_string(),
            "{keys} keys"
        );
        let sql = "SELECT count(*) FROM wide WHERE NOT EXISTS (FROM listed WHERE k = n)";
        assert_eq!(
            single(&mut connection, sql),
            (60_000 - expected).to_string(),
            "{keys} keys"
        );
        let sql = "SELECT count(*) FROM wide WHERE n NOT IN (SELECT k FROM listed UNION ALL SELECT NULL)";
        assert_eq!(single(&mut connection, sql), "0", "{keys} keys");
    }
}
