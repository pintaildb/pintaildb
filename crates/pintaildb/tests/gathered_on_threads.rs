//! Windows, UNION ALL, Top-N and cross products take their rows from all threads. Each query must give the same rows on
//! eight threads as on one, in the same order: also where nothing in the query orders them, and where many rows tie.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Result<Vec<Vec<String>>, String> {
    let result = connection.query(sql).map_err(|e| e.to_string())?;
    Ok((0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap_or("NULL".into()))
                .collect()
        })
        .collect())
}

fn connection() -> (Database, Connection) {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    for sql in [
        // several row groups
        "CREATE TABLE facts AS SELECT i::INTEGER AS id, CASE WHEN i % 13 = 0 THEN NULL ELSE (i * 7919 % 997)::INTEGER \
         END AS item, (i * 31 % 50)::INTEGER AS day, CASE WHEN i % 17 = 0 THEN NULL ELSE (i * 104729 % 10007)::DECIMAL(9,2) \
         END AS price, 'a long name of a category: ' || (i * 7919 % 23) AS category FROM range(300000) r(i)",
        "CREATE TABLE small AS SELECT i AS k, 'name ' || i AS name FROM range(3) r(i)",
        "CREATE TABLE none AS SELECT i AS k FROM range(3) r(i) WHERE i > 5",
        "CREATE TABLE items AS SELECT (i * 3)::INTEGER AS item, i AS kind FROM range(400) r(i)",
    ] {
        rows(&mut connection, sql).unwrap();
    }
    (database, connection)
}

/// The rows on one thread, which those on eight must be.
fn same_on_threads(connection: &mut Connection, sql: &str) -> Result<Vec<Vec<String>>, String> {
    rows(connection, "SET threads = 1").unwrap();
    let one = rows(connection, sql);
    rows(connection, "SET threads = 8").unwrap();
    for _ in 0..3 {
        let many = rows(connection, sql);
        if let (Ok(one), Ok(many)) = (&one, &many) {
            assert_eq!(one.len(), many.len(), "{sql}");
            if let Some(at) = (0..one.len()).find(|&at| one[at] != many[at]) {
                panic!("{sql}: row {at} is {:?}, on one thread {:?}", many[at], one[at]);
            }
        } else {
            assert_eq!(one, many, "{sql}");
        }
    }
    one
}

#[test]
fn windows() {
    let (_database, mut connection) = connection();
    for window in [
        "row_number() OVER (PARTITION BY item ORDER BY day)",
        "rank() OVER (PARTITION BY category ORDER BY price DESC), dense_rank() OVER (PARTITION BY category ORDER BY day)",
        "sum(price) OVER (PARTITION BY item ORDER BY day ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW)",
        "max(price) OVER (PARTITION BY item), min(category) OVER (PARTITION BY item ORDER BY id)",
        "avg(price) FILTER (day > 20) OVER (PARTITION BY item ORDER BY id ROWS BETWEEN 3 PRECEDING AND 2 FOLLOWING)",
        "max(price) FILTER (id % 3 = 0) OVER (PARTITION BY item ORDER BY day), min(day) OVER (PARTITION BY item ORDER BY \
         price ROWS UNBOUNDED PRECEDING), max(DISTINCT price) OVER (PARTITION BY category)",
        "count(DISTINCT day) OVER (PARTITION BY item, day % 3)",
        "lag(category, 2, 'none') OVER (PARTITION BY item ORDER BY id), lead(id) OVER (PARTITION BY day ORDER BY id)",
        "first_value(price IGNORE NULLS) OVER (PARTITION BY item ORDER BY id)",
        "sum(price) OVER (PARTITION BY item ORDER BY day RANGE BETWEEN 5 PRECEDING AND 5 FOLLOWING)",
        "sum(day) OVER (PARTITION BY item ORDER BY day GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES)",
        "ntile(4) OVER (PARTITION BY item ORDER BY id), percent_rank() OVER (PARTITION BY item ORDER BY day)",
        // one partition, and one for each row
        "sum(day) OVER (ORDER BY price, id)",
        "row_number() OVER (PARTITION BY id ORDER BY day)",
    ] {
        let found = same_on_threads(&mut connection, &format!("SELECT id, category, {window} FROM facts"));
        assert_eq!(found.unwrap().len(), 300000, "{window}");
    }
    // an input that comes in small pieces, one of no rows, and windows on windows
    same_on_threads(
        &mut connection,
        "SELECT id, sum(day) OVER (PARTITION BY item ORDER BY id) FROM facts WHERE id % 5 = 0 AND price < 4000",
    )
    .unwrap();
    same_on_threads(
        &mut connection,
        "SELECT rank() OVER (PARTITION BY item ORDER BY id) FROM facts WHERE id < 0",
    )
    .unwrap();
    same_on_threads(
        &mut connection,
        "SELECT *, max(s) OVER (PARTITION BY day ORDER BY id) FROM (SELECT id, day, sum(price) OVER (PARTITION BY item \
         ORDER BY id) AS s FROM facts)",
    )
    .unwrap();
    // an error on a thread
    let failed = same_on_threads(
        &mut connection,
        "SELECT sum(day) OVER (PARTITION BY item ORDER BY id ROWS BETWEEN 1000 - id PRECEDING AND CURRENT ROW) FROM facts",
    );
    assert!(failed.unwrap_err().contains("cannot be negative"));
}

/// A running `min` or `max` keeps the position of its value; with EXCLUDE, or of text, it does not.
#[test]
fn running_extremes() {
    let (_database, mut connection) = connection();
    for (over, filter) in [
        ("ORDER BY day", "true"),
        ("ORDER BY day, id ROWS UNBOUNDED PRECEDING", "id % 5 = 1"),
        (
            "ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING",
            "price > 5000",
        ),
        ("ORDER BY day GROUPS UNBOUNDED PRECEDING", "false"),
    ] {
        for argument in [
            "price",
            "day",
            "id::UTINYINT",
            "price::HUGEINT",
            "DATE '2000-01-01' + day",
        ] {
            let argument = argument.replace("id::", "(id % 200)::");
            for function in ["min", "max"] {
                // the list of the frame's values has no path of its own
                let sql = format!(
                    "SELECT count(*) FROM (SELECT {function}({argument}) FILTER ({filter}) OVER w AS running, \
                     list_{function}(list({argument}) FILTER ({filter}) OVER w) AS listed FROM facts WHERE id % 60 < 2 \
                     WINDOW w AS (PARTITION BY item {over})) WHERE running IS DISTINCT FROM listed"
                );
                assert_eq!(same_on_threads(&mut connection, &sql).unwrap(), [["0"]], "{sql}");
            }
        }
    }
}

#[test]
fn unions() {
    let (_database, mut connection) = connection();
    for sql in [
        "SELECT id, category FROM facts UNION ALL SELECT id, 'again' FROM facts WHERE day = 7",
        // few rows of each morsel, a child of one thread, one without rows
        "SELECT id, price FROM facts WHERE id % 1000 = 1 UNION ALL SELECT k, NULL FROM none UNION ALL \
         SELECT k, k FROM small UNION ALL SELECT id, price FROM facts WHERE id % 3 = 1",
        // rows that a join matched nothing with come after those it did
        "SELECT id, kind FROM facts FULL JOIN items USING (item) UNION ALL SELECT id, day FROM facts",
        "SELECT day, count(*), sum(price), min(category) FROM (SELECT * FROM facts UNION ALL SELECT * FROM facts WHERE \
         id % 2 = 0) GROUP BY day ORDER BY day",
        "SELECT * FROM (SELECT id FROM facts UNION ALL SELECT -id FROM facts) LIMIT 10 OFFSET 299995",
    ] {
        same_on_threads(&mut connection, sql).unwrap();
    }
}

#[test]
fn top_n() {
    let (_database, mut connection) = connection();
    for (orders, limit) in [
        // ties in every morsel: the first rows of the input are the ones kept
        ("day", "LIMIT 100"),
        ("day DESC", "LIMIT 5000 OFFSET 1000"),
        ("item NULLS FIRST", "LIMIT 100"),
        ("item DESC NULLS LAST, day", "LIMIT 3000"),
        ("category, price DESC", "LIMIT 10"),
        ("price, id", "LIMIT 70000"),
        ("id DESC", "LIMIT 0"),
        ("id DESC", "LIMIT 1"),
        ("1", "LIMIT 7 OFFSET 299990"),
    ] {
        for filter in ["true", "id % 7 = 3", "price > 9000", "id < 50"] {
            let sql = format!("SELECT id, item, day FROM facts WHERE {filter} ORDER BY {orders} {limit}");
            same_on_threads(&mut connection, &sql).unwrap();
        }
    }
    // rows of a join's other side come after those of its probe
    same_on_threads(
        &mut connection,
        "SELECT id, kind FROM facts FULL JOIN items USING (item) ORDER BY day NULLS FIRST LIMIT 200",
    )
    .unwrap();
}

#[test]
fn cross_products() {
    let (_database, mut connection) = connection();
    let found = same_on_threads(&mut connection, "SELECT id, name FROM facts, small").unwrap();
    assert_eq!(found.len(), 900000);
    for sql in [
        "SELECT id, k FROM facts, none",
        "SELECT day, count(*), sum(price * k) FROM facts, small GROUP BY day ORDER BY day",
        "SELECT count(*) FROM facts, (SELECT max(price) AS most FROM facts) WHERE price > 0.5 * most",
        "SELECT a.id, b.id FROM (SELECT id FROM facts WHERE id < 3000) a, (SELECT id FROM facts WHERE id % 60000 = 0) b",
    ] {
        same_on_threads(&mut connection, sql).unwrap();
    }
}

/// `coalesce` copies the values of each argument as they are stored; the same as a CASE, for arguments with no, some
/// and only NULLs, constants among them.
#[test]
fn coalesce_is_a_case() {
    let (_database, mut connection) = connection();
    for (a, b, c) in [
        ("price", "id", "0"),
        ("nullif(id % 3, 0)", "nullif(id % 5, 0)", "id"),
        ("nullif(id % 3, 0)", "nullif(id % 5, 0)", "NULL"),
        ("NULL::INTEGER", "nullif(day, 3)", "7"),
        (
            "nullif(category, category)",
            "nullif(category, 'none')",
            "'a constant that is not inlined'",
        ),
        (
            "CASE WHEN id % 2 = 0 THEN [id] END",
            "CASE WHEN id % 3 = 0 THEN [id, NULL] END",
            "[]",
        ),
        (
            "CASE WHEN id % 2 = 0 THEN {'a': id} END",
            "CASE WHEN id % 3 = 0 THEN {'a': 1} END",
            "NULL",
        ),
    ] {
        let sql = format!(
            "SELECT count(*) FROM facts WHERE coalesce({a}, {b}, {c}) IS DISTINCT FROM \
             CASE WHEN ({a}) IS NOT NULL THEN {a} WHEN ({b}) IS NOT NULL THEN {b} ELSE {c} END"
        );
        assert_eq!(same_on_threads(&mut connection, &sql).unwrap(), [["0"]], "{sql}");
    }
}
