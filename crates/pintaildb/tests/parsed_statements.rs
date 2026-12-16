//! `Connection::query_statement` and the other entry points for a statement already parsed or built: they run it as
//! running its text would.

use pintaildb::ast::{self, ExprKind, Statement};
use pintaildb::{ArrowStreamItem, Connection, Database, QueryResult, StreamItem};

fn connection() -> Connection {
    let db = Database::open_in_memory().unwrap();
    let mut conn = db.connect().unwrap();
    conn.query(
        "CREATE TABLE orders AS SELECT i AS id, i % 3 AS region, i * 1.5 AS price, 'o' || i AS name \
         FROM range(10) t(i)",
    )
    .unwrap();
    conn
}

/// Names, then each row as text.
fn rows(result: &QueryResult) -> Vec<String> {
    let mut out = vec![result.names.join("|")];
    for row in 0..result.row_count() {
        let cells: Vec<String> = (0..result.column_count())
            .map(|column| {
                result
                    .value(column, row)
                    .try_to_string()
                    .unwrap_or_else(|_| "NULL".into())
            })
            .collect();
        out.push(cells.join("|"));
    }
    out
}

fn one(conn: &Connection, sql: &str) -> Statement {
    let mut statements = conn.parse(sql).unwrap();
    assert_eq!(statements.len(), 1, "{sql}");
    statements.remove(0)
}

#[test]
fn parsed_statements_give_what_their_text_gives() {
    let mut conn = connection();
    for sql in [
        "SELECT region, sum(price) AS revenue, count(*) FROM orders GROUP BY region ORDER BY region",
        "SELECT * EXCLUDE (name) FROM orders WHERE price > 3 ORDER BY id DESC LIMIT 3",
        "SELECT id, row_number() OVER (PARTITION BY region ORDER BY id DESC) AS n FROM orders ORDER BY id",
        "WITH t AS (SELECT * FROM orders WHERE id < 4) SELECT a.id, b.id FROM t a JOIN t b ON a.id = b.id + 1 ORDER BY 1",
        "SELECT region FROM orders UNION ALL BY NAME SELECT 7 AS region ORDER BY 1",
        "PIVOT orders ON region USING count(*) GROUP BY name ORDER BY ALL",
        "SELECT * FROM orders QUALIFY row_number() OVER (PARTITION BY region ORDER BY id) = 1 ORDER BY id",
        "SELECT CASE WHEN id % 2 = 0 THEN 'even' ELSE 'odd' END AS parity, count(*) FROM orders GROUP BY 1 ORDER BY 1",
        "SELECT * FROM (VALUES (1, 'a'), (2, 'b')) v(x, y) ORDER BY x",
        "SELECT list(id ORDER BY id DESC) FROM orders",
    ] {
        let text = conn.query(sql).unwrap();
        let parsed = conn.query_statement(one(&conn, sql)).unwrap();
        assert_eq!(rows(&parsed), rows(&text), "{sql}");
    }
}

#[test]
fn statements_that_change_things_run_too() {
    let mut conn = connection();
    for sql in [
        "CREATE TABLE copy AS SELECT * FROM orders WHERE region = 1",
        "INSERT INTO copy SELECT * FROM orders WHERE region = 2",
        "UPDATE copy SET price = 0 WHERE id = 1",
        "DELETE FROM copy WHERE id = 2",
        "CREATE VIEW cheap AS SELECT id FROM copy WHERE price < 5",
    ] {
        conn.query_statement(one(&conn, sql)).unwrap();
    }
    let result = conn.query("SELECT id FROM cheap ORDER BY id").unwrap();
    assert_eq!(rows(&result), ["id", "1"]);
    // the view's query is the statement's own, printed: it reads the table as it is now
    conn.query("INSERT INTO copy VALUES (100, 1, 1.0, 'x')").unwrap();
    let result = conn.query("SELECT count(*) FROM cheap").unwrap();
    assert_eq!(rows(&result)[1], "2");
}

#[test]
fn a_statement_can_be_built_from_parts() {
    let mut conn = connection();
    let Statement::Select(mut select) = one(&conn, "SELECT id, name FROM orders ORDER BY id") else {
        panic!("not a SELECT");
    };
    let ast::QueryNodeKind::Select(node) = &mut select.node.kind else {
        panic!("not a SELECT node");
    };
    node.where_clause = Some(Box::new(conn.parse_expression("price >= 9 AND region <> 0").unwrap()));
    node.select_list
        .push(conn.parse_expression("price * 2 AS doubled").unwrap());
    let result = conn.query_statement(Statement::Select(select)).unwrap();
    assert_eq!(rows(&result), ["id|name|doubled", "7|o7|21.0", "8|o8|24.0"]);
}

#[test]
fn parsing_follows_the_session_settings() {
    let mut conn = connection();
    let divide = |conn: &mut Connection| {
        let statement = one(conn, "SELECT 7 / 2 AS q");
        rows(&conn.query_statement(statement).unwrap())[1].clone()
    };
    assert_eq!(divide(&mut conn), "3.5");
    conn.query("SET integer_division = true").unwrap();
    assert_eq!(divide(&mut conn), "3");
    let expression = conn.parse_expression("7 / 2").unwrap();
    assert!(
        matches!(expression.kind, ExprKind::Function(_)),
        "{:?}",
        expression.kind
    );
    assert_eq!(expression.to_string(), "(7 // 2)");
}

#[test]
fn preparing_gives_the_result_columns_without_running() {
    let mut conn = connection();
    let prepared = conn
        .prepare_parsed(one(
            &conn,
            "SELECT region, sum(price) AS revenue FROM orders GROUP BY region",
        ))
        .unwrap();
    let (names, types) = prepared.result_columns().unwrap();
    assert_eq!(names, ["region", "revenue"]);
    assert_eq!(types.len(), 2);
    // preparing an INSERT checks it without inserting
    conn.prepare_parsed(one(&conn, "INSERT INTO orders SELECT * FROM orders"))
        .unwrap();
    assert_eq!(rows(&conn.query("SELECT count(*) FROM orders").unwrap())[1], "10");
    let prepared = conn
        .prepare_parsed(one(&conn, "SELECT name FROM orders WHERE id = ?"))
        .unwrap();
    let result = conn.execute(&prepared, &[pintaildb::Value::integer(4)]).unwrap();
    assert_eq!(rows(&result), ["name", "o4"]);
}

#[test]
fn streams_and_arrow_give_the_same_rows() {
    let mut conn = connection();
    let sql = "SELECT id, name FROM orders WHERE region = 1 ORDER BY id";
    let mut names = Vec::new();
    let mut streamed = 0;
    conn.query_statement_stream(one(&conn, sql), |item| {
        match item {
            StreamItem::Columns { names: n, .. } => names = n,
            StreamItem::Chunk(chunk) => streamed += chunk.len(),
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(names, ["id", "name"]);
    assert_eq!(streamed, 3);

    let batches = conn.query_statement_arrow(one(&conn, sql), 2).unwrap();
    assert_eq!(batches.iter().map(|b| b.num_rows()).sum::<usize>(), 3);
    assert_eq!(batches[0].schema().field(1).name(), "name");

    let mut arrow_rows = 0;
    conn.query_statement_arrow_stream(one(&conn, sql), |item| {
        if let ArrowStreamItem::Batch(batch) = item {
            arrow_rows += batch.num_rows();
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(arrow_rows, 3);
}

#[test]
fn errors_point_into_the_printed_statement() {
    let mut conn = connection();
    let Statement::Select(mut select) = one(&conn, "SELECT id FROM orders") else {
        panic!("not a SELECT");
    };
    let ast::QueryNodeKind::Select(node) = &mut select.node.kind else {
        panic!("not a SELECT node");
    };
    node.select_list.push(conn.parse_expression("pricee").unwrap());
    let error = conn.query_statement(Statement::Select(select)).unwrap_err().to_string();
    assert!(error.contains("pricee"), "{error}");
    assert!(error.contains("price"), "a candidate is named: {error}");
}

#[test]
fn query_statement_runs_in_a_transaction_as_text_does() {
    let mut conn = connection();
    conn.query_statement(one(&conn, "BEGIN TRANSACTION")).unwrap();
    conn.query_statement(one(&conn, "DELETE FROM orders")).unwrap();
    conn.query_statement(one(&conn, "ROLLBACK")).unwrap();
    assert_eq!(rows(&conn.query("SELECT count(*) FROM orders").unwrap())[1], "10");
}
