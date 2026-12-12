//! Frames (`pintaildb::frame`): each one gives the rows of the SQL it stands for, and the SQL it prints reads as a
//! person would write it.

use pintaildb::frame::{ConcatHow, Frame, JoinHow, all, call, col, exclude, len, lit, sql_expr, when};
use pintaildb::{Connection, Database, LogicalType, QueryResult, Value};

fn connection() -> Connection {
    let db = Database::open_in_memory().unwrap();
    let mut conn = db.connect().unwrap();
    conn.query(
        "CREATE TABLE orders AS SELECT i AS id, i % 3 AS region, (i * 1.5)::DOUBLE AS price, i % 4 AS qty, \
         CASE WHEN i % 5 = 0 THEN NULL ELSE 'o' || i END AS note FROM range(12) t(i);
         CREATE TABLE regions AS SELECT * FROM (VALUES (0, 'north'), (1, 'south'), (3, 'west')) v(region, name);",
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
                let value = result.value(column, row);
                if value.is_null() {
                    "NULL".into()
                } else {
                    value.try_to_string().unwrap()
                }
            })
            .collect();
        out.push(cells.join("|"));
    }
    out
}

/// The frame's rows equal the SQL's.
#[track_caller]
fn same(conn: &mut Connection, frame: &Frame, sql: &str) {
    let expected = rows(&conn.query(sql).unwrap());
    let actual = frame
        .collect(conn)
        .unwrap_or_else(|e| panic!("{e}\n{}", frame.to_sql(conn).unwrap_or_default()));
    let sql_text = frame.to_sql(conn).unwrap();
    assert_eq!(rows(&actual), expected, "{sql_text}");
    // the SQL the frame prints gives the same rows: callers that only have text (Python) run that
    let printed = conn.query(&sql_text).unwrap_or_else(|e| panic!("{e}\n{sql_text}"));
    assert_eq!(rows(&printed), expected, "printed: {sql_text}");
}

#[test]
fn filter_select_and_sort() {
    let mut conn = connection();
    let frame = Frame::table("orders")
        .filter(col("price").gt(lit(3)) & col("note").is_not_null())
        .select([col("id"), (col("price") * col("qty")).alias("total")])
        .sort([col("total").desc(), col("id").asc()]);
    same(
        &mut conn,
        &frame,
        "SELECT id, price * qty AS total FROM orders WHERE price > 3 AND note IS NOT NULL ORDER BY total DESC, id",
    );
    assert_eq!(
        frame.to_sql(&mut conn).unwrap(),
        "SELECT id, (price * qty) AS total FROM orders WHERE ((price > 3) AND (note IS NOT NULL)) ORDER BY total DESC \
         NULLS FIRST, id ASC NULLS FIRST"
    );
}

#[test]
fn filters_merge_into_one_where() {
    let mut conn = connection();
    let frame = Frame::table("orders")
        .filter(col("region").eq(lit(1)))
        .filter(col("qty").gt(lit(0)));
    same(&mut conn, &frame, "SELECT * FROM orders WHERE region = 1 AND qty > 0");
    let sql = frame.to_sql(&mut conn).unwrap();
    assert_eq!(sql.matches("SELECT").count(), 1, "{sql}");
}

#[test]
fn polars_names() {
    let mut conn = connection();
    let frame = Frame::table("orders").select([col("price").sum(), len(), col("id").max().alias("top")]);
    assert_eq!(frame.columns(&mut conn).unwrap(), ["price", "len", "top"]);
    let frame = Frame::table("orders").select([col("qty") + col("id"), lit(1), col("note").is_null()]);
    assert_eq!(frame.columns(&mut conn).unwrap(), ["qty", "literal", "note"]);
}

#[test]
fn with_columns_replaces_in_place_and_appends() {
    let mut conn = connection();
    let frame = Frame::table("orders")
        .with_columns([
            (col("price") * lit(2)).alias("price"),
            (col("id") + lit(100)).alias("big_id"),
        ])
        .sort(["id"]);
    same(
        &mut conn,
        &frame,
        "SELECT id, region, price * 2 AS price, qty, note, id + 100 AS big_id FROM orders ORDER BY id",
    );
    // a column it starts from names it
    let frame = Frame::table("orders").with_columns([col("qty").fill_null(lit(0)) + lit(1)]);
    assert_eq!(
        frame.columns(&mut conn).unwrap(),
        ["id", "region", "price", "qty", "note"]
    );
}

#[test]
fn drop_and_rename() {
    let mut conn = connection();
    let frame = Frame::table("orders")
        .drop(["note", "qty"])
        .rename([("price", "cost")])
        .sort(["id"]);
    same(
        &mut conn,
        &frame,
        "SELECT id, region, price AS cost FROM orders ORDER BY id",
    );
    let frame = Frame::table("orders").select([exclude(["note"])]).limit(2);
    assert_eq!(frame.columns(&mut conn).unwrap(), ["id", "region", "price", "qty"]);
    let frame = Frame::table("orders").select([all()]).limit(2);
    assert_eq!(frame.columns(&mut conn).unwrap().len(), 5);
}

#[test]
fn group_by_and_aggregate() {
    let mut conn = connection();
    let frame = Frame::table("orders")
        .group_by(["region"])
        .agg([
            col("price").sum().alias("revenue"),
            col("note").count().alias("notes"),
            col("qty").n_unique().alias("qtys"),
            len(),
        ])
        .sort(["region"]);
    same(
        &mut conn,
        &frame,
        "SELECT region, sum(price) AS revenue, count(note) AS notes, count(DISTINCT qty) AS qtys, count(*) AS len \
         FROM orders GROUP BY region ORDER BY region",
    );
    // an aggregate over the whole frame
    let frame = Frame::table("orders").select([col("price").mean(), col("id").max()]);
    same(
        &mut conn,
        &frame,
        "SELECT avg(price) AS price, max(id) AS id FROM orders",
    );
    // a key that is an expression, and a filter after the aggregate
    let frame = Frame::table("orders")
        .group_by([(col("id") % lit(2)).alias("parity")])
        .agg([col("price").sum()])
        .filter(col("price").gt(lit(40)))
        .sort(["parity"]);
    same(
        &mut conn,
        &frame,
        "SELECT * FROM (SELECT id % 2 AS parity, sum(price) AS price FROM orders GROUP BY id % 2) WHERE price > 40 \
         ORDER BY parity",
    );
}

#[test]
fn sort_by_an_expression_of_aggregates() {
    let mut conn = connection();
    let frame = Frame::table("orders")
        .group_by(["region"])
        .agg([col("price").sum()])
        .sort([(col("price") * lit(-1)).asc()]);
    same(
        &mut conn,
        &frame,
        "SELECT region, sum(price) AS price FROM orders GROUP BY region ORDER BY sum(price) DESC",
    );
}

#[test]
fn limit_slice_and_unique() {
    let mut conn = connection();
    let frame = Frame::table("orders").sort(["id"]).slice(3, Some(4));
    same(&mut conn, &frame, "SELECT * FROM orders ORDER BY id LIMIT 4 OFFSET 3");
    // a sort after a limit sorts the limited rows
    let frame = Frame::table("orders").sort(["id"]).head(5).sort([col("id").desc()]);
    same(
        &mut conn,
        &frame,
        "SELECT * FROM (SELECT * FROM orders ORDER BY id LIMIT 5) ORDER BY id DESC",
    );
    let frame = Frame::table("orders").select(["region"]).unique(None).sort(["region"]);
    same(&mut conn, &frame, "SELECT DISTINCT region FROM orders ORDER BY region");
    let frame = Frame::table("orders")
        .unique(Some(&["region"]))
        .select(["region"])
        .sort(["region"]);
    same(&mut conn, &frame, "SELECT DISTINCT region FROM orders ORDER BY region");
}

#[test]
fn joins() {
    let mut conn = connection();
    let orders = Frame::table("orders").select(["id", "region"]);
    let regions = Frame::table("regions");
    let cases = [
        (
            JoinHow::Inner,
            "SELECT o.id, o.region, r.name FROM orders o JOIN regions r ON o.region = r.region ORDER BY id",
        ),
        (
            JoinHow::Left,
            "SELECT o.id, o.region, r.name FROM orders o LEFT JOIN regions r ON o.region = r.region ORDER BY id",
        ),
        (
            JoinHow::Right,
            "SELECT o.id, r.region, r.name FROM orders o RIGHT JOIN regions r ON o.region = r.region \
             ORDER BY id NULLS LAST",
        ),
        (
            JoinHow::Full,
            "SELECT o.id, o.region, r.region AS region_right, r.name FROM orders o FULL JOIN regions r \
             ON o.region = r.region ORDER BY id NULLS LAST",
        ),
        (
            JoinHow::Semi,
            "SELECT id, region FROM orders WHERE region IN (SELECT region FROM regions) ORDER BY id",
        ),
        (
            JoinHow::Anti,
            "SELECT id, region FROM orders WHERE region NOT IN (SELECT region FROM regions) ORDER BY id",
        ),
    ];
    for (how, sql) in cases {
        let frame = orders
            .join(&regions, &["region"], &["region"], how)
            .sort([col("id").asc().nulls_last()]);
        same(&mut conn, &frame, sql);
    }
}

#[test]
fn join_keys_of_other_names_and_clashing_columns() {
    let mut conn = connection();
    let regions = Frame::table("regions").rename([("region", "rid")]);
    let frame = Frame::table("orders")
        .select(["id", "region"])
        .join(&regions, &["region"], &["rid"], JoinHow::Inner)
        .sort(["id"]);
    assert_eq!(frame.columns(&mut conn).unwrap(), ["id", "region", "name"]);
    // a frame joined with itself: the right columns get the suffix
    let small = Frame::table("orders")
        .select(["id", "qty"])
        .filter(col("id").lt(lit(3)));
    let frame = small.join(&small, &["id"], &["id"], JoinHow::Inner).sort(["id"]);
    same(
        &mut conn,
        &frame,
        "SELECT a.id, a.qty, b.qty AS qty_right FROM orders a JOIN orders b ON a.id = b.id WHERE a.id < 3 ORDER BY id",
    );
    let frame = small.cross_join(&small).sort(["id", "id_right"]);
    assert_eq!(
        frame.columns(&mut conn).unwrap(),
        ["id", "qty", "id_right", "qty_right"]
    );
    assert_eq!(frame.collect(&mut conn).unwrap().row_count(), 9);
}

#[test]
fn concat_vertical_and_diagonal() {
    let mut conn = connection();
    let a = Frame::table("orders")
        .select(["id", "region"])
        .filter(col("id").lt(lit(2)));
    let b = Frame::table("orders")
        .select(["id", "region"])
        .filter(col("id").gt(lit(10)));
    let frame = Frame::concat([a.clone(), b], ConcatHow::Vertical).sort(["id"]);
    same(
        &mut conn,
        &frame,
        "SELECT id, region FROM orders WHERE id < 2 OR id > 10 ORDER BY id",
    );
    let c = Frame::table("regions").select(["name", "region"]);
    let frame = Frame::concat([a, c], ConcatHow::Diagonal).sort([col("id").asc().nulls_last(), col("name").asc()]);
    assert_eq!(frame.columns(&mut conn).unwrap(), ["id", "region", "name"]);
    assert_eq!(frame.collect(&mut conn).unwrap().row_count(), 5);
}

#[test]
fn expressions() {
    let mut conn = connection();
    let frame = Frame::table("orders")
        .select([
            col("id"),
            when(col("qty").eq(lit(0)))
                .then(lit("none"))
                .when(col("qty").lt(lit(2)))
                .then(lit("few"))
                .otherwise(lit("many"))
                .alias("size"),
            col("region").is_in([lit(0), lit(2)]).alias("edge"),
            col("price").is_between(lit(3), lit(6)).alias("mid"),
            col("note").fill_null(lit("-")).alias("note"),
            col("id").cast(LogicalType::VARCHAR).alias("text"),
            call("upper", [col("note")]).alias("loud"),
            (-col("price")).abs().round(0).alias("rounded"),
            (!col("qty").gt(lit(1))).alias("small"),
            sql_expr("id * 10 AS tens").unwrap(),
            lit(Value::bigint(7)).alias("seven"),
            lit(2.5).alias("half"),
        ])
        .sort(["id"]);
    same(
        &mut conn,
        &frame,
        "SELECT id, CASE WHEN qty = 0 THEN 'none' WHEN qty < 2 THEN 'few' ELSE 'many' END AS size, \
         region IN (0, 2) AS edge, price BETWEEN 3 AND 6 AS mid, coalesce(note, '-') AS note, \
         id::VARCHAR AS text, upper(note) AS loud, round(abs(-price), 0) AS rounded, NOT (qty > 1) AS small, \
         id * 10 AS tens, 7::BIGINT AS seven, 2.5::DOUBLE AS half FROM orders ORDER BY id",
    );
    let schema = frame.schema(&mut conn).unwrap();
    assert_eq!(schema[10].1, LogicalType::BIGINT);
    assert_eq!(schema[11].1, LogicalType::DOUBLE);
}

#[test]
fn sources() {
    let mut conn = connection();
    let frame = Frame::sql("SELECT id, qty FROM orders WHERE id < 4")
        .unwrap()
        .filter(col("qty").gt(lit(1)));
    same(&mut conn, &frame, "SELECT id, qty FROM orders WHERE id < 4 AND qty > 1");
    let frame = Frame::values([vec![lit(1), lit("a")], vec![lit(2), lit("b")]], &["n", "s"]).sort([col("n").desc()]);
    same(
        &mut conn,
        &frame,
        "SELECT * FROM (VALUES (1, 'a'), (2, 'b')) v(n, s) ORDER BY n DESC",
    );
    let frame = Frame::scan("range", [lit(5)], []).select([col("range").sum()]);
    same(&mut conn, &frame, "SELECT sum(range) AS range FROM range(5)");
    assert!(Frame::sql("DELETE FROM orders").is_err());
}

#[test]
fn parquet_round_trip() {
    let mut conn = connection();
    let dir = std::env::temp_dir().join(format!("pintaildb-frames-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("orders.parquet");
    let path = path.to_str().unwrap();
    conn.query(&format!("COPY orders TO '{path}' (FORMAT parquet)"))
        .unwrap();
    let frame = Frame::scan_parquet(path)
        .filter(col("region").eq(lit(2)))
        .group_by(["region"])
        .agg([col("price").sum()]);
    same(
        &mut conn,
        &frame,
        &format!("SELECT region, sum(price) AS price FROM read_parquet('{path}') WHERE region = 2 GROUP BY region"),
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn arrow_and_explain() {
    let mut conn = connection();
    let frame = Frame::table("orders").filter(col("region").eq(lit(0))).select(["id"]);
    let batches = frame.to_arrow(&mut conn, 2).unwrap();
    assert_eq!(batches.iter().map(|b| b.num_rows()).sum::<usize>(), 4);
    let mut streamed = 0;
    frame
        .stream_arrow(&mut conn, |item| {
            if let pintaildb::ArrowStreamItem::Batch(batch) = item {
                streamed += batch.num_rows();
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(streamed, 4);
    let plan = frame.explain(&mut conn).unwrap();
    assert!(plan.contains("orders"), "{plan}");
}

#[test]
fn errors() {
    let mut conn = connection();
    let error = Frame::table("orders")
        .select(["pricee"])
        .collect(&mut conn)
        .unwrap_err();
    assert!(error.to_string().contains("pricee"), "{error}");
    let error = Frame::table("orders")
        .with_columns([all()])
        .collect(&mut conn)
        .unwrap_err();
    assert!(error.to_string().contains("no name"), "{error}");
    let error = Frame::table("orders")
        .join(&Frame::table("regions"), &["region"], &[], JoinHow::Inner)
        .collect(&mut conn)
        .unwrap_err();
    assert!(error.to_string().contains("keys"), "{error}");
}

#[test]
fn frames_are_plain_data() {
    fn send_sync<T: Send + Sync + Clone>() {}
    send_sync::<Frame>();
    let frame = Frame::table("orders").filter(col("id").gt(lit(1)));
    let copy = frame.clone();
    assert_eq!(frame, copy);
}

#[test]
fn nested_steps_plan_as_flat_sql() {
    let mut conn = connection();
    let frame = Frame::table("orders")
        .with_columns([(col("price") * col("qty")).alias("total")])
        .filter(col("id").gt(lit(5)))
        .select(["id", "total"]);
    let flat = Frame::sql("SELECT id, price * qty AS total FROM orders WHERE id > 5").unwrap();
    let sql = frame.to_sql(&mut conn).unwrap();
    assert!(sql.matches("SELECT").count() > 1, "the frame nests: {sql}");
    // the same operators, with the filter in the scan; a projection's label may name an alias or its expression
    let shape = |plan: String| -> Vec<String> {
        plan.lines()
            .filter_map(|line| {
                if let Some(rest) = line.trim().strip_prefix("╭─ ") {
                    return rest.split(" ─").next().map(str::to_string);
                }
                let line = line.trim_matches(|c: char| c == '│' || c == ' ');
                line.starts_with("Filters").then(|| line.to_string())
            })
            .collect()
    };
    let (nested, flat) = (frame.explain(&mut conn).unwrap(), flat.explain(&mut conn).unwrap());
    assert_eq!(shape(nested.clone()), shape(flat.clone()), "{sql}\n{nested}\n{flat}");
    assert!(nested.contains("Filters: id > 5"), "{nested}");
}
