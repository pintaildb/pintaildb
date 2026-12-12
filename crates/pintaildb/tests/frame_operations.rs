//! The phase 5 frame operations: windows, namespaces, selectors, pivot, unpivot and the rest, each checked against
//! the SQL it stands for, run as a statement and as printed text.

use pintaildb::frame::selectors::{self, by_name, numeric, string};
use pintaildb::frame::{AsofStrategy, Expr, Frame, SampleSize, col, lit, row_number};
use pintaildb::{Connection, Database, QueryResult};

fn connection() -> Connection {
    let db = Database::open_in_memory().unwrap();
    let mut conn = db.connect().unwrap();
    conn.query(
        "CREATE TABLE orders AS SELECT i AS id, i % 3 AS region, (i * 1.5)::DOUBLE AS price, i % 4 AS qty, \
         CASE WHEN i % 5 = 0 THEN NULL ELSE 'o' || i END AS note FROM range(12) t(i);
         CREATE TABLE regions AS SELECT * FROM (VALUES (0, 'north'), (1, 'south'), (3, 'west')) v(region, name);
         CREATE TABLE ticks AS SELECT * FROM (VALUES (1, 'a', 10), (5, 'a', 20), (3, 'b', 30), (9, 'a', 40)) v(t, k, px);
         CREATE TABLE lists AS SELECT * FROM (VALUES (1, [1, 2, 3], 'Ab c'), (2, [], ' x '), (3, NULL, NULL)) v(id, l, s);
         CREATE TABLE days AS SELECT DATE '2024-03-15' + (i * 40)::INTEGER AS d, TIMESTAMP '2024-03-15 10:20:30' + i * INTERVAL 5 HOUR AS ts FROM range(3) r(i);",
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

/// The frame's rows equal the SQL's (the names are checked where a test cares).
#[track_caller]
fn same(conn: &mut Connection, frame: &Frame, sql: &str) {
    let expected = rows(&conn.query(sql).unwrap());
    let actual = frame
        .collect(conn)
        .unwrap_or_else(|e| panic!("{e}\n{}", frame.to_sql(conn).unwrap_or_default()));
    let sql_text = frame.to_sql(conn).unwrap();
    assert_eq!(rows(&actual)[1..], expected[1..], "{sql_text}");
    // the SQL the frame prints gives the same rows: callers that only have text (Python) run that
    let printed = conn.query(&sql_text).unwrap_or_else(|e| panic!("{e}\n{sql_text}"));
    assert_eq!(rows(&printed), rows(&actual), "printed: {sql_text}");
}

#[test]
fn windows() {
    let mut conn = connection();
    let frame = Frame::table("orders")
        .select([
            col("id"),
            col("price").sum().over(["region"]).alias("region_total"),
            (col("price") - col("price").mean().over(["region"])).alias("off_mean"),
            row_number().over_ordered(["region"], [col("id").desc()]).alias("rn"),
            col("price").rank(true).alias("price_rank"),
            col("qty").dense_rank(false).over(["region"]).alias("qty_rank"),
            col("price")
                .shift(1)
                .over_ordered(Vec::<Expr>::new(), ["id"])
                .alias("prev"),
            col("price")
                .shift(-2)
                .over_ordered(Vec::<Expr>::new(), ["id"])
                .alias("next2"),
            col("price")
                .diff(1)
                .over_ordered(Vec::<Expr>::new(), ["id"])
                .alias("delta"),
            col("qty").cum_sum().over_ordered(["region"], ["id"]).alias("running"),
            col("qty")
                .cum_max()
                .over_ordered(Vec::<Expr>::new(), ["id"])
                .alias("high"),
            col("note")
                .forward_fill()
                .over_ordered(Vec::<Expr>::new(), ["id"])
                .alias("ffill"),
            col("note")
                .backward_fill()
                .over_ordered(Vec::<Expr>::new(), ["id"])
                .alias("bfill"),
        ])
        .sort(["id"]);
    same(
        &mut conn,
        &frame,
        "SELECT id, sum(price) OVER (PARTITION BY region), price - avg(price) OVER (PARTITION BY region), \
         row_number() OVER (PARTITION BY region ORDER BY id DESC), rank() OVER (ORDER BY price DESC NULLS LAST), \
         dense_rank() OVER (PARTITION BY region ORDER BY qty NULLS LAST), lag(price, 1) OVER (ORDER BY id), \
         lead(price, 2) OVER (ORDER BY id), price - lag(price, 1) OVER (ORDER BY id), \
         sum(qty) OVER (PARTITION BY region ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW), \
         max(qty) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW), \
         last_value(note IGNORE NULLS) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW), \
         first_value(note IGNORE NULLS) OVER (ORDER BY id ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) \
         FROM orders ORDER BY id",
    );
    let names = frame.columns(&mut conn).unwrap();
    assert_eq!(names[1], "region_total");
    // a window keeps the column's name, as an aggregate does
    let plain = Frame::table("orders").select([col("price").max().over(["region"])]);
    assert_eq!(plain.columns(&mut conn).unwrap(), ["price"]);
}

#[test]
fn string_date_and_list_functions() {
    let mut conn = connection();
    let frame = Frame::table("lists")
        .select([
            col("id"),
            col("s").str().to_uppercase().alias("up"),
            col("s").str().to_lowercase().alias("low"),
            col("s").str().len_chars().alias("n"),
            col("s").str().strip_chars().alias("trimmed"),
            col("s").str().contains("b").alias("has_b"),
            col("s").str().contains_literal("b").alias("has_b2"),
            col("s").str().starts_with("A").alias("starts"),
            col("s").str().replace_all("[a-z]", "_").alias("masked"),
            col("s").str().slice(1, Some(2)).alias("mid"),
            col("s").str().split(" ").alias("words"),
            col("s").str().pad_start(5, "*").alias("padded"),
            col("l").list().len().alias("len"),
            col("l").list().get(0).alias("first"),
            col("l").list().last().alias("last"),
            col("l").list().sum().alias("total"),
            col("l").list().contains(lit(2)).alias("has2"),
            col("l").list().join("-").alias("joined"),
        ])
        .sort(["id"]);
    same(
        &mut conn,
        &frame,
        "SELECT id, upper(s), lower(s), length(s), trim(s), regexp_matches(s, 'b'), contains(s, 'b'), \
         starts_with(s, 'A'), regexp_replace(s, '[a-z]', '_', 'g'), substring(s, 2, 2), string_split(s, ' '), \
         lpad(s, 5, '*'), len(l), l[1], l[-1], list_sum(l), list_contains(l, 2), array_to_string(l, '-') \
         FROM lists ORDER BY id",
    );
    assert_eq!(
        Frame::table("lists")
            .select([col("s").str().to_uppercase()])
            .columns(&mut conn)
            .unwrap(),
        ["s"]
    );
    let dates = Frame::table("days").select([
        col("d").dt().year().alias("y"),
        col("d").dt().month().alias("m"),
        col("d").dt().day().alias("dd"),
        col("d").dt().weekday().alias("wd"),
        col("d").dt().truncate("month").alias("month_start"),
        col("d").dt().strftime("%d/%m").alias("text"),
        col("ts").dt().hour().alias("h"),
        col("ts").dt().date().alias("day"),
        col("d")
            .dt()
            .strftime("%Y-%m-%d")
            .str()
            .to_date("%Y-%m-%d")
            .alias("back"),
    ]);
    same(
        &mut conn,
        &dates,
        "SELECT year(d), month(d), day(d), isodow(d), date_trunc('month', d), strftime(d, '%d/%m'), hour(ts), \
         ts::DATE, strptime(strftime(d, '%Y-%m-%d'), '%Y-%m-%d')::DATE FROM days",
    );
}

#[test]
fn selectors_pick_columns_by_type_and_name() {
    let mut conn = connection();
    let numeric_cols = Frame::table("orders").select([numeric()]);
    assert_eq!(
        numeric_cols.columns(&mut conn).unwrap(),
        ["id", "region", "price", "qty"]
    );
    assert_eq!(
        Frame::table("orders")
            .select([string() | by_name(["id"])])
            .columns(&mut conn)
            .unwrap(),
        ["id", "note"]
    );
    assert_eq!(
        Frame::table("orders")
            .select([numeric() - selectors::matches("^(id|qty)$")])
            .columns(&mut conn)
            .unwrap(),
        ["region", "price"]
    );
    assert_eq!(
        Frame::table("orders").select([!numeric()]).columns(&mut conn).unwrap(),
        ["note"]
    );
    assert_eq!(
        Frame::table("orders")
            .select([selectors::starts_with(["pr", "qt"]) & selectors::float()])
            .columns(&mut conn)
            .unwrap(),
        ["price"]
    );
    let sums = Frame::table("orders")
        .group_by(["region"])
        .agg([numeric().expr().sum()]);
    assert_eq!(
        sums.columns(&mut conn).unwrap(),
        ["region", "id", "region", "price", "qty"].map(String::from)[..]
    );
    let doubled = Frame::table("orders")
        .with_columns([numeric().expr() * lit(2)])
        .sort(["id"]);
    same(
        &mut conn,
        &doubled,
        "SELECT id * 2 AS id, region * 2 AS region, price * 2 AS price, qty * 2 AS qty, note FROM orders ORDER BY id",
    );
    let err = Frame::table("orders")
        .filter(numeric().expr().gt(lit(0)))
        .collect(&mut conn)
        .unwrap_err();
    assert!(err.to_string().contains("selector"), "{err}");
    let err = Frame::table("orders")
        .select([by_name(["nope"])])
        .collect(&mut conn)
        .unwrap_err();
    assert!(err.to_string().contains("nope"), "{err}");
}

#[test]
fn pivot_and_unpivot() {
    let mut conn = connection();
    let wide = Frame::table("orders")
        .pivot("region", &["qty"], &["price"], "sum")
        .sort(["qty"]);
    same(
        &mut conn,
        &wide,
        "SELECT * FROM (PIVOT (SELECT qty, region, price FROM orders) ON region USING sum(price) GROUP BY qty) \
         ORDER BY qty",
    );
    assert_eq!(wide.columns(&mut conn).unwrap(), ["qty", "0", "1", "2"]);
    let two = Frame::table("orders").pivot("region", &["qty"], &["price", "id"], "max");
    assert!(two.columns(&mut conn).unwrap().contains(&"0_price".to_string()));
    let long = Frame::table("orders")
        .select(["id", "region", "qty"])
        .unpivot(&["region", "qty"], &["id"], "column", "number")
        .sort(["id", "column"]);
    same(
        &mut conn,
        &long,
        "SELECT * FROM (UNPIVOT (SELECT id, region, qty FROM orders) ON region, qty INTO NAME \"column\" VALUE number) \
         ORDER BY id, \"column\"",
    );
    let rest = Frame::table("orders")
        .select(["id", "region", "qty"])
        .unpivot(&[], &["id"], "variable", "value");
    assert_eq!(rest.columns(&mut conn).unwrap(), ["id", "variable", "value"]);
    assert_eq!(rest.collect(&mut conn).unwrap().row_count(), 24);
    assert!(
        Frame::table("orders")
            .pivot("nope", &[], &["price"], "sum")
            .collect(&mut conn)
            .is_err()
    );
    // with no index, the other columns are the index
    let rest = Frame::table("orders")
        .select(["qty", "region", "price"])
        .pivot("region", &[], &["price"], "sum");
    assert_eq!(rest.columns(&mut conn).unwrap(), ["qty", "0", "1", "2"]);
}

#[test]
fn explode_fill_and_drop_nulls() {
    let mut conn = connection();
    same(
        &mut conn,
        &Frame::table("lists").explode(["l"]).sort(["id", "l"]),
        "SELECT * REPLACE (unnest(l) AS l) FROM lists ORDER BY id, l",
    );
    same(
        &mut conn,
        &Frame::table("orders").fill_null(lit("-"), None).sort(["id"]),
        "SELECT * REPLACE (coalesce(note, '-') AS note) FROM orders ORDER BY id",
    );
    same(
        &mut conn,
        &Frame::table("lists")
            .select(["id", "s"])
            .fill_null(lit(0), None)
            .sort(["id"]),
        "SELECT id, s FROM lists ORDER BY id",
    );
    same(
        &mut conn,
        &Frame::table("lists").fill_null(lit("?"), Some(&["s"])).sort(["id"]),
        "SELECT * REPLACE (coalesce(s, '?') AS s) FROM lists ORDER BY id",
    );
    same(
        &mut conn,
        &Frame::table("orders").drop_nulls(None).sort(["id"]),
        "SELECT * FROM orders WHERE note IS NOT NULL ORDER BY id",
    );
    same(
        &mut conn,
        &Frame::table("lists").drop_nulls(Some(&["l"])).sort(["id"]),
        "SELECT * FROM lists WHERE l IS NOT NULL ORDER BY id",
    );
}

#[test]
fn row_index_tail_and_sample() {
    let mut conn = connection();
    let indexed = Frame::table("orders")
        .filter(col("qty").eq(lit(1)))
        .with_row_index("n", 10);
    assert_eq!(
        indexed.columns(&mut conn).unwrap()[..2],
        ["n".to_string(), "id".to_string()]
    );
    let result = indexed.collect(&mut conn).unwrap();
    let mut ns: Vec<String> = (0..result.row_count())
        .map(|r| result.value(0, r).try_to_string().unwrap())
        .collect();
    ns.sort();
    assert_eq!(ns, ["10", "11", "12"]);
    same(
        &mut conn,
        &Frame::table("orders").sort(["id"]).tail(3),
        "SELECT * FROM orders ORDER BY id LIMIT 3 OFFSET 9",
    );
    same(
        &mut conn,
        &Frame::table("orders").sort(["id"]).tail(50),
        "SELECT * FROM orders ORDER BY id",
    );
    let rows = Frame::table("orders").sample(SampleSize::Rows(5), Some(7));
    assert_eq!(rows.collect(&mut conn).unwrap().row_count(), 5);
    let filtered = Frame::table("orders")
        .filter(col("id").lt(lit(6)))
        .sample(SampleSize::Rows(20), Some(1));
    assert_eq!(filtered.collect(&mut conn).unwrap().row_count(), 6);
    let all = Frame::table("orders").sample(SampleSize::Fraction(1.0), Some(3));
    assert_eq!(all.collect(&mut conn).unwrap().row_count(), 12);
    let sql = rows.to_sql(&mut conn).unwrap();
    assert!(sql.to_lowercase().contains("using sample 5 (reservoir, 7)"), "{sql}");
}

#[test]
fn asof_join() {
    let mut conn = connection();
    conn.query("CREATE TABLE quotes AS SELECT * FROM (VALUES (0, 'a', 1.0), (4, 'a', 2.0), (2, 'b', 3.0), (8, 'b', 4.0)) v(t, k, bid)")
        .unwrap();
    let backward = Frame::table("ticks")
        .join_asof(
            &Frame::table("quotes"),
            "t",
            "t",
            &["k"],
            &["k"],
            AsofStrategy::Backward,
            "_right",
        )
        .sort(["t"]);
    same(
        &mut conn,
        &backward,
        "SELECT a.t, a.k, a.px, b.bid FROM ticks a ASOF LEFT JOIN quotes b ON a.k = b.k AND a.t >= b.t ORDER BY a.t",
    );
    assert_eq!(backward.columns(&mut conn).unwrap(), ["t", "k", "px", "bid"]);
    let forward = Frame::table("ticks")
        .join_asof(
            &Frame::table("quotes"),
            "t",
            "t",
            &[],
            &[],
            AsofStrategy::Forward,
            "_right",
        )
        .sort(["t"]);
    same(
        &mut conn,
        &forward,
        "SELECT a.t, a.k, a.px, b.k AS k_right, b.bid FROM ticks a ASOF LEFT JOIN quotes b ON a.t <= b.t ORDER BY a.t",
    );
}

#[test]
fn cache_and_writers() {
    let mut conn = connection();
    let expensive = Frame::table("orders").group_by(["region"]).agg([col("price").sum()]);
    let cached = expensive.cache(&mut conn).unwrap();
    conn.query("DELETE FROM orders").unwrap();
    // the cached rows were taken before the delete
    assert_eq!(cached.collect(&mut conn).unwrap().row_count(), 3);
    assert_eq!(expensive.collect(&mut conn).unwrap().row_count(), 0);

    let dir = std::env::temp_dir().join(format!("pintaildb-frame-writers-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let parquet = dir.join("out.parquet");
    let csv = dir.join("out.csv");
    let source = Frame::table("regions").sort(["region"]);
    source.write_parquet(&mut conn, parquet.to_str().unwrap()).unwrap();
    source.write_csv(&mut conn, csv.to_str().unwrap()).unwrap();
    source.create_table(&mut conn, "regions copy").unwrap();
    for frame in [
        Frame::scan_parquet(parquet.to_str().unwrap()),
        Frame::scan_csv(csv.to_str().unwrap()),
        Frame::table("regions copy"),
    ] {
        same(
            &mut conn,
            &frame.sort(["region"]),
            "SELECT * FROM regions ORDER BY region",
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn errors_name_their_step() {
    let mut conn = connection();
    let frame = Frame::table("orders")
        .filter(col("price").gt(lit(1)))
        .with_columns([(col("qty") * lit(2)).alias("double")])
        .select(["id", "pricee"])
        .sort(["id"]);
    let err = frame.collect(&mut conn).unwrap_err();
    assert_eq!(err.kind, pintaildb::ErrorKind::Binder);
    assert!(err.message.starts_with("in `select` (step 4): "), "{}", err.message);
    assert!(err.message.contains("pricee"), "{}", err.message);
    // the same from every way of running it
    let schema = frame.schema(&mut conn).unwrap_err();
    assert!(schema.message.starts_with("in `select` (step 4)"), "{}", schema.message);
    assert!(
        frame.to_sql(&mut conn).is_ok(),
        "printing binds nothing that fails here"
    );
    // a missing table is the source, step 1
    let missing = Frame::table("nope")
        .filter(col("a").gt(lit(1)))
        .collect(&mut conn)
        .unwrap_err();
    assert!(
        missing.message.starts_with("in `source` (step 1): "),
        "{}",
        missing.message
    );
    assert_eq!(missing.kind, pintaildb::ErrorKind::Catalog);
    // a step that needs its input's columns while lowering
    let unnamed = Frame::table("orders").with_columns([lit(1) + lit(2)]).select(["id"]);
    let ok = unnamed.collect(&mut conn);
    assert!(ok.is_ok(), "a constant is named literal");
    // the right side of a join is numbered before the join
    let bad_right = Frame::table("regions").filter(col("nam").eq(lit("x")));
    let joined = Frame::table("orders").filter(col("id").gt(lit(0))).join(
        &bad_right,
        &["region"],
        &["region"],
        pintaildb::frame::JoinHow::Inner,
    );
    let err = joined.collect(&mut conn).unwrap_err();
    assert!(err.message.starts_with("in `filter` (step 4): "), "{}", err.message);
    // an error in a step's own arguments
    let err = Frame::table("orders")
        .join(
            &Frame::table("regions"),
            &["region"],
            &[],
            pintaildb::frame::JoinHow::Inner,
        )
        .collect(&mut conn)
        .unwrap_err();
    assert!(err.message.starts_with("in `join` (step 3): "), "{}", err.message);
    // an error found only while reading rows names no step
    let cast = Frame::table("orders")
        .select([col("note").cast(pintaildb::LogicalType::new(pintaildb::LogicalTypeId::Integer))]);
    let err = cast.collect(&mut conn).unwrap_err();
    assert!(!err.message.starts_with("in `"), "{}", err.message);
    assert!(cast.diagnose(&mut conn).is_none());
}

#[test]
fn set_operations() {
    let mut conn = connection();
    let a = Frame::table("orders").select(["region"]);
    let b = Frame::values([vec![lit(1)], vec![lit(5)]], &["region"]);
    same(
        &mut conn,
        &a.union(&b).sort(["region"]),
        "SELECT region FROM orders UNION SELECT 1 UNION SELECT 5 ORDER BY 1",
    );
    same(
        &mut conn,
        &a.intersect(&b),
        "SELECT region FROM orders INTERSECT SELECT 1",
    );
    same(
        &mut conn,
        &a.except(&b).sort(["region"]),
        "SELECT region FROM orders EXCEPT SELECT 1 ORDER BY 1",
    );
}

#[test]
fn group_by_maintains_order() {
    let mut conn = connection();
    conn.query("CREATE TABLE seq AS SELECT (i * 7919) % 1000 AS k, i AS v FROM range(200000) r(i)")
        .unwrap();
    let frame = Frame::table("seq")
        .group_by(["k"])
        .maintain_order()
        .agg([col("v").count()]);
    assert_eq!(frame.columns(&mut conn).unwrap(), ["k", "v"]);
    same(
        &mut conn,
        &frame,
        "SELECT k, count(v) FROM (SELECT *, row_number() OVER () AS rn FROM seq) GROUP BY k ORDER BY min(rn)",
    );
    let first: Vec<String> = {
        let result = frame.head(3).collect(&mut conn).unwrap();
        (0..3).map(|r| result.value(0, r).try_to_string().unwrap()).collect()
    };
    assert_eq!(first, ["0", "919", "838"]);
}

#[test]
fn join_on_expressions() {
    let mut conn = connection();
    conn.query("CREATE TABLE names AS SELECT * FROM (VALUES ('NORTH', 'N'), ('South', 'S')) v(label, code)")
        .unwrap();
    let joined = Frame::table("regions")
        .join_on(
            &Frame::table("names"),
            [col("name").str().to_uppercase()],
            [col("label").str().to_uppercase()],
            pintaildb::frame::JoinHow::Inner,
            "_right",
        )
        .sort(["region"]);
    assert_eq!(joined.columns(&mut conn).unwrap(), ["region", "name", "label", "code"]);
    same(
        &mut conn,
        &joined,
        "SELECT r.region, r.name, n.label, n.code FROM regions r JOIN names n ON upper(r.name) = upper(n.label) \
         ORDER BY r.region",
    );
    // keys of arithmetic, mixed with a named key
    let shifted = Frame::table("orders")
        .select(["id", "region"])
        .join_on(
            &Frame::table("regions"),
            [col("region") + lit(1)],
            [col("region")],
            pintaildb::frame::JoinHow::Left,
            "_right",
        )
        .sort(["id"]);
    assert_eq!(
        shifted.columns(&mut conn).unwrap(),
        ["id", "region", "region_right", "name"]
    );
    same(
        &mut conn,
        &shifted,
        "SELECT o.id, o.region, r.region, r.name FROM orders o LEFT JOIN regions r ON o.region + 1 = r.region ORDER BY o.id",
    );
}

#[test]
fn explode_refuses_lists_of_different_lengths() {
    let mut conn = connection();
    conn.query("CREATE TABLE pairs AS SELECT * FROM (VALUES (1, [1, 2], ['a', 'b']), (2, [3], NULL)) v(id, n, s)")
        .unwrap();
    same(
        &mut conn,
        &Frame::table("pairs").explode(["n", "s"]).sort(["id", "n"]),
        "SELECT * REPLACE (unnest(n) AS n, unnest(s) AS s) FROM pairs ORDER BY id, n",
    );
    conn.query("INSERT INTO pairs VALUES (3, [1, 2, 3], ['x'])").unwrap();
    let err = Frame::table("pairs")
        .explode(["n", "s"])
        .collect(&mut conn)
        .unwrap_err();
    assert!(err.message.contains("differ in length"), "{}", err.message);
}
