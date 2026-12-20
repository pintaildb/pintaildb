//! `length` of lists: flat, constant, and picked out of others by a filter or a join.

use pintaildb::Database;

#[test]
fn lengths_of_lists() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection
        .query(
            "CREATE TABLE t AS SELECT i, CASE WHEN i % 5 > 0 THEN range(i % 4) END AS l, CASE WHEN i % 3 = 0 THEN [NULL, 'a'] ELSE [] END AS s
             FROM range(5000) r(i)",
        )
        .unwrap();
    let mut value = |sql: &str| {
        let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        result.value(0, 0).try_to_string().unwrap()
    };
    let wrong = "count(*) FILTER (length(l) IS DISTINCT FROM CASE WHEN i % 5 > 0 THEN i % 4 END
        OR length(s) IS DISTINCT FROM CASE WHEN i % 3 = 0 THEN 2 ELSE 0 END)";
    assert_eq!(value(&format!("SELECT {wrong} FROM t")), "0");
    assert_eq!(value(&format!("SELECT {wrong} FROM t WHERE i % 7 = 2")), "0");
    assert_eq!(
        value(&format!("SELECT {wrong} FROM t JOIN range(3) USING (i)").replace("range(3)", "range(3) u(i)")),
        "0"
    );
    assert_eq!(value("SELECT sum(length(l)) FROM t"), "6000");
    assert_eq!(value("SELECT length([[1, 2], NULL, [3]])"), "3");
    assert_eq!(value("SELECT length(NULL::INTEGER[]) IS NULL"), "true");
}
