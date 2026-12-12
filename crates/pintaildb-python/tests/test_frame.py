"""Frames: queries as method chains over typed expressions (`pintaildb.frames`), checked against the SQL they stand for."""

import pyarrow as pa
import pyarrow.parquet as pq
import pytest

import pintaildb
from pintaildb import frames
from pintaildb.frames import Expr, Frame, all, call, col, concat, exclude, lit, sql_expr, when


@pytest.fixture
def orders(con):
    con.execute(
        "CREATE TABLE orders AS SELECT i AS id, i % 3 AS region, (i * 1.5)::DOUBLE AS price, i % 4 AS qty, "
        "CASE WHEN i % 5 = 0 THEN NULL ELSE 'o' || i END AS note FROM range(12) t(i);"
        "CREATE TABLE regions AS SELECT * FROM (VALUES (0, 'north'), (1, 'south'), (3, 'west')) v(region, name);"
    )
    return con.frame("orders")


def rows(con, sql):
    return con.execute(sql).fetchall()


def test_filter_select_sort(con, orders):
    frame = (
        orders.filter(col("price") > 3, col("note").is_not_null())
        .select("id", total=col("price") * col("qty"))
        .sort("total", "id", descending=[True, False])
    )
    assert isinstance(frame, Frame)
    assert frame.columns == ["id", "total"]
    assert frame.fetchall() == rows(
        con, "SELECT id, price * qty AS total FROM orders WHERE price > 3 AND note IS NOT NULL ORDER BY total DESC, id"
    )
    assert frame.sql().startswith("SELECT id, (price * qty) AS total FROM orders WHERE")


def test_constants_on_either_side(con, orders):
    frame = orders.select("id", a=2 * col("id") + 1, b=10 - col("id"), c=col("note") == "o1").sort("id")
    assert frame.fetchall() == rows(con, "SELECT id, 2 * id + 1, 10 - id, note = 'o1' FROM orders ORDER BY id")


def test_bool_of_an_expression_refuses():
    with pytest.raises(TypeError, match="ambiguous"):
        bool(col("a") == 1)
    with pytest.raises(TypeError):
        (col("a") == 1) and (col("b") == 2)  # noqa: B015


def test_with_columns_group_by_agg(con, orders):
    frame = (
        orders.with_columns(price=col("price") * 2, big=col("id") + 100)
        .group_by("region")
        .agg(col("price").sum().alias("revenue"), frames.len(), notes=col("note").count())
        .sort("region")
    )
    assert frame.columns == ["region", "revenue", "len", "notes"]
    assert frame.fetchall() == rows(
        con, "SELECT region, sum(price * 2), count(*), count(note) FROM orders GROUP BY region ORDER BY region"
    )


def test_polars_names(orders):
    assert orders.select(col("price").sum(), col("id").max()).columns == ["price", "id"]
    assert orders.select(col("qty") + col("id"), lit(1)).columns == ["qty", "literal"]


def test_drop_rename_exclude_all(orders):
    assert orders.drop("note", "qty").rename({"price": "cost"}).columns == ["id", "region", "cost"]
    assert orders.select(exclude("note")).columns == ["id", "region", "price", "qty"]
    assert orders.select(all()).columns == ["id", "region", "price", "qty", "note"]


def test_joins(con, orders):
    regions = con.frame("regions")
    small = orders.select("id", "region")
    inner = small.join(regions, on="region").sort("id")
    assert inner.columns == ["id", "region", "name"]
    assert inner.fetchall() == rows(
        con, "SELECT o.id, o.region, r.name FROM orders o JOIN regions r USING (region) ORDER BY id"
    )
    left = small.join(regions, on="region", how="left").sort("id")
    assert len(left.fetchall()) == 12
    anti = small.join(regions, on="region", how="anti").sort("id")
    assert [r[0] for r in anti.fetchall()] == [2, 5, 8, 11]
    renamed = regions.rename({"region": "rid"})
    keyed = small.join(renamed, left_on="region", right_on="rid")
    assert keyed.columns == ["id", "region", "name"]
    full = small.join(regions, on="region", how="full")
    assert full.columns == ["id", "region", "region_right", "name"]
    cross = small.head(2).join(small.head(3), how="cross")
    assert cross.columns == ["id", "region", "id_right", "region_right"]
    assert len(cross.fetchall()) == 6
    with pytest.raises(pintaildb.InvalidInputException):
        small.join(regions, how="sideways", on="region")


def test_concat_unique_slice(con, orders):
    a = orders.filter(col("id") < 2).select("id", "region")
    b = orders.filter(col("id") > 10).select("id", "region")
    assert concat([a, b]).sort("id").fetchall() == rows(
        con, "SELECT id, region FROM orders WHERE id < 2 OR id > 10 ORDER BY id"
    )
    diagonal = concat([a, con.frame("regions")], how="diagonal")
    assert diagonal.columns == ["id", "region", "name"]
    assert orders.select("region").unique().sort("region").fetchall() == [(0,), (1,), (2,)]
    assert orders.sort("id").slice(3, 2).fetchall() == rows(con, "SELECT * FROM orders ORDER BY id LIMIT 2 OFFSET 3")


def test_expressions(con, orders):
    frame = orders.select(
        "id",
        size=when(col("qty") == 0).then("none").when(col("qty") < 2).then("few").otherwise("many"),
        edge=col("region").is_in([0, 2]),
        mid=col("price").is_between(3, 6),
        filled=col("note").fill_null("-"),
        text=col("id").cast("VARCHAR"),
        loud=call("upper", col("note")),
        tens=sql_expr("id * 10"),
        small=~(col("qty") > 1),
        half=col("id") // 2,
    ).sort("id")
    assert frame.fetchall() == rows(
        con,
        "SELECT id, CASE WHEN qty = 0 THEN 'none' WHEN qty < 2 THEN 'few' ELSE 'many' END, region IN (0, 2), "
        "price BETWEEN 3 AND 6, coalesce(note, '-'), id::VARCHAR, upper(note), id * 10, NOT (qty > 1), id // 2 "
        "FROM orders ORDER BY id",
    )
    assert isinstance(col("a").sum(), Expr)
    assert "sum(a)" in str(col("a").sum())


def test_outputs(orders, tmp_path):
    frame = orders.filter(col("region") == 0).select("id", "price").sort("id")
    table = frame.collect()
    assert isinstance(table, pa.Table)
    assert table.column("id").to_pylist() == [0, 3, 6, 9]
    assert frame.to_arrow().num_rows == 4
    assert list(frame.to_pandas()["id"]) == [0, 3, 6, 9]
    assert frame.schema == {"id": "BIGINT", "price": "DOUBLE"}
    assert "orders" in frame.explain()
    path = tmp_path / "out.parquet"
    frame.write_parquet(str(path))
    assert pq.read_table(path).num_rows == 4
    assert frame.relation().fetchall() == frame.fetchall()
    assert pa.table(frame).num_rows == 4  # the Arrow PyCapsule stream


def test_polars_out_and_in(con):
    pl = pytest.importorskip("polars")
    df = pl.DataFrame({"k": ["a", "b", "a"], "v": [1, 2, 3]})
    frame = con.frame(df).group_by("k").agg(col("v").sum()).sort("k")
    out = frame.to_polars()
    assert out["k"].to_list() == ["a", "b"]
    assert out["v"].to_list() == [4, 2]
    # Polars reads a frame through the Arrow stream
    assert pl.DataFrame(frame).shape == (2, 2)


def test_pandas_in(con):
    pd = pytest.importorskip("pandas")
    df = pd.DataFrame({"x": [1, 2, 3]})
    assert con.frame(df).filter(col("x") >= 2).fetchall() == [(2,), (3,)]


def test_scans(con, tmp_path):
    path = tmp_path / "t.csv"
    path.write_text("a,b\n1,x\n2,y\n")
    frame = con.scan_csv(str(path), header=True).filter(col("a") > 1)
    assert frame.fetchall() == [(2, "y")]
    con.execute(f"COPY (SELECT range AS n FROM range(4)) TO '{tmp_path / 'n.parquet'}' (FORMAT parquet)")
    assert con.scan_parquet(str(tmp_path / "n.parquet")).select(col("n").sum()).fetchall() == [(6,)]


def test_relation_and_module_level(con, orders):
    rel = con.sql("SELECT * FROM orders WHERE id < 3")
    assert con.frame(rel).select("id").sort("id").fetchall() == [(0,), (1,), (2,)]
    with pytest.raises(pintaildb.NotSupportedError):
        con.frame(con.sql("SELECT ?::INTEGER AS x", params=[1]))
    default = pintaildb.frame(pa.table({"x": [5, 6]})).select(col("x").max())
    assert default.fetchall() == [(6,)]
    assert pintaildb.col("a").alias("b") is not None


def test_errors(con, orders):
    with pytest.raises(pintaildb.BinderException):
        orders.select("pricee").fetchall()
    with pytest.raises(pintaildb.CatalogException):
        con.frame("nope").fetchall()
    with pytest.raises(TypeError):
        orders.select(3.5)
    with pytest.raises(pintaildb.InvalidInputException):
        concat([orders, pintaildb.connect().frame("x")])


# Phase 5: windows, namespaces, selectors and the other operations


def test_windows(con, orders):
    frame = orders.select(
        "id",
        total=col("price").sum().over("region"),
        off=col("price") - col("price").mean().over("region"),
        rn=frames.row_number().over("region", order_by="id", descending=True),
        r=col("qty").rank("dense").over("region"),
        o=col("price").rank("ordinal", descending=True),
        prev=col("price").shift().over(order_by="id"),
        delta=col("price").diff().over(order_by="id"),
        running=col("qty").cum_sum().over("region", order_by="id"),
        ffill=col("note").forward_fill().over(order_by="id"),
    ).sort("id")
    assert frame.fetchall() == rows(
        con,
        "SELECT id, sum(price) OVER (PARTITION BY region), price - avg(price) OVER (PARTITION BY region), "
        "row_number() OVER (PARTITION BY region ORDER BY id DESC), "
        "dense_rank() OVER (PARTITION BY region ORDER BY qty NULLS LAST), "
        "row_number() OVER (ORDER BY price DESC NULLS LAST), lag(price) OVER (ORDER BY id), "
        "price - lag(price) OVER (ORDER BY id), "
        "sum(qty) OVER (PARTITION BY region ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW), "
        "last_value(note IGNORE NULLS) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) "
        "FROM orders ORDER BY id",
    )
    assert orders.select(col("price").max().over("region")).columns == ["price"]
    assert orders.with_columns(col("price").rank("ordinal")).columns == ["id", "region", "price", "qty", "note"]
    with pytest.raises(ValueError, match="rank method"):
        col("a").rank("average")


def test_namespaces(con):
    con.execute(
        "CREATE TABLE things AS SELECT * FROM (VALUES (1, 'Ab c', [1, 2, 3], DATE '2024-03-15'), "
        "(2, ' x ', [], DATE '2023-12-31')) v(id, s, l, d)"
    )
    frame = con.frame("things").select(
        "id",
        col("s").str.to_uppercase(),
        n=col("s").str.len_chars(),
        b=col("s").str.contains("b", literal=True),
        t=col("s").str.strip_chars(),
        r=col("s").str.replace_all(" ", "_", literal=True),
        first=col("l").list.first(),
        total=col("l").list.sum(),
        y=col("d").dt.year(),
        m=col("d").dt.truncate("month"),
        text=col("d").dt.to_string("%d.%m"),
    ).sort("id")
    assert frame.columns[1] == "s"
    assert frame.fetchall() == rows(
        con,
        "SELECT id, upper(s), length(s), contains(s, 'b'), trim(s), replace(s, ' ', '_'), l[1], list_sum(l), "
        "year(d), date_trunc('month', d), strftime(d, '%d.%m') FROM things ORDER BY id",
    )


def test_selectors(con, orders):
    import pintaildb.selectors as cs

    assert orders.select(cs.numeric()).columns == ["id", "region", "price", "qty"]
    assert orders.select(cs.string() | cs.by_name("id")).columns == ["id", "note"]
    assert orders.select(cs.all() - cs.numeric()).columns == ["note"]
    assert orders.select(~cs.integer()).columns == ["price", "note"]
    assert orders.select(cs.starts_with("pr", "qt") & cs.float()).columns == ["price"]
    assert orders.select(cs.matches("^(id|qty)$")).columns == ["id", "qty"]
    sums = orders.group_by("region").agg(cs.by_name("price", "qty").sum()).sort("region")
    assert sums.fetchall() == rows(con, "SELECT region, sum(price), sum(qty) FROM orders GROUP BY region ORDER BY 1")
    doubled = orders.with_columns(cs.numeric() * 2).sort("id")
    assert doubled.columns == ["id", "region", "price", "qty", "note"]
    assert doubled.fetchall()[1] == (2, 2, 3.0, 2, "o1")
    upper = orders.with_columns(cs.string().str.to_uppercase()).filter(col("id") == 1)
    assert upper.fetchall() == [(1, 1, 1.5, 1, "O1")]
    with pytest.raises(pintaildb.InvalidInputException, match="selector"):
        orders.filter(cs.numeric() > 0).fetchall()
    with pytest.raises(pintaildb.BinderException, match="nope"):
        orders.select(cs.by_name("nope")).fetchall()


def test_pivot_unpivot_explode(con, orders):
    wide = orders.pivot("region", index="qty", values="price", aggregate_function="sum").sort("qty")
    assert wide.columns == ["qty", "0", "1", "2"]
    assert wide.fetchall() == rows(
        con, "SELECT * FROM (PIVOT (SELECT qty, region, price FROM orders) ON region USING sum(price) GROUP BY qty) ORDER BY qty"
    )
    long = orders.select("id", "region", "qty").unpivot(index="id").sort("id", "variable")
    assert long.columns == ["id", "variable", "value"]
    assert long.fetchall()[:2] == [(0, "qty", 0), (0, "region", 0)]
    con.execute("CREATE TABLE lists AS SELECT * FROM (VALUES (1, [1, 2]), (2, [3])) v(id, l)")
    assert con.frame("lists").explode("l").sort("id", "l").fetchall() == [(1, 1), (1, 2), (2, 3)]


def test_nulls_index_tail_sample(con, orders):
    assert orders.fill_null("-").filter(col("id") == 0).fetchall() == [(0, 0, 0.0, 0, "-")]
    assert len(orders.drop_nulls().fetchall()) == 9
    assert len(orders.drop_nulls(subset="id").fetchall()) == 12
    indexed = orders.filter(col("qty") == 1).with_row_index("n", offset=1)
    assert indexed.columns[:2] == ["n", "id"]
    assert sorted(r[0] for r in indexed.fetchall()) == [1, 2, 3]
    assert orders.sort("id").tail(2).fetchall() == rows(con, "SELECT * FROM orders ORDER BY id LIMIT 2 OFFSET 10")
    assert len(orders.sample(4, seed=1).fetchall()) == 4
    assert len(orders.sample(fraction=1.0, seed=1).fetchall()) == 12
    with pytest.raises(ValueError):
        orders.sample()


def test_join_asof_and_cache(con):
    con.execute(
        "CREATE TABLE ticks AS SELECT * FROM (VALUES (1, 'a', 10), (5, 'a', 20), (3, 'b', 30)) v(t, k, px);"
        "CREATE TABLE quotes AS SELECT * FROM (VALUES (0, 'a', 1.0), (4, 'a', 2.0), (2, 'b', 3.0)) v(t, k, bid)"
    )
    joined = con.frame("ticks").join_asof(con.frame("quotes"), on="t", by="k").sort("t")
    assert joined.columns == ["t", "k", "px", "bid"]
    assert joined.fetchall() == [(1, "a", 10, 1.0), (3, "b", 30, 3.0), (5, "a", 20, 2.0)]
    forward = con.frame("ticks").join_asof(con.frame("quotes"), on="t", by="k", strategy="forward").sort("t")
    assert forward.fetchall() == [(1, "a", 10, 2.0), (3, "b", 30, None), (5, "a", 20, None)]
    cached = con.frame("ticks").filter(col("px") > 15).cache()
    con.execute("DELETE FROM ticks")
    assert len(cached.fetchall()) == 2


def test_errors_name_their_step(con, orders):
    frame = orders.filter(col("price") > 1).with_columns(double=col("qty") * 2).select("id", "pricee")
    with pytest.raises(pintaildb.BinderException, match=r"in `select` \(step 4\): .*pricee"):
        frame.fetchall()
    with pytest.raises(pintaildb.BinderException, match=r"in `select` \(step 4\)"):
        frame.columns  # noqa: B018
    with pytest.raises(pintaildb.CatalogException, match=r"in `source` \(step 1\)"):
        con.frame("nope").filter(col("a") > 1).to_polars()
    regions = con.frame("regions").filter(col("nam") == "x")
    with pytest.raises(pintaildb.BinderException, match=r"in `filter` \(step 3\)"):
        orders.join(regions, on="region").fetchall()


def test_set_operations_and_ordered_groups(con, orders):
    a = orders.select("region")
    b = con.frame(pa.table({"region": [1, 5]}))
    assert a.union(b).sort("region").fetchall() == [(0,), (1,), (2,), (5,)]
    assert a.intersect(b).fetchall() == [(1,)]
    assert a.except_(b).sort("region").fetchall() == [(0,), (2,)]
    con.execute("CREATE TABLE seq AS SELECT (i * 7919) % 1000 AS k, i AS v FROM range(100000) r(i)")
    ordered = con.frame("seq").group_by("k", maintain_order=True).agg(col("v").min())
    assert [r[0] for r in ordered.head(3).fetchall()] == [0, 919, 838]


def test_join_on_expressions(con, orders):
    con.execute("CREATE TABLE names AS SELECT * FROM (VALUES ('NORTH', 'N'), ('South', 'S')) v(label, code)")
    joined = con.frame("regions").join(
        con.frame("names"), left_on=col("name").str.to_uppercase(), right_on=col("label").str.to_uppercase()
    )
    assert joined.sort("region").fetchall() == [(0, "north", "NORTH", "N"), (1, "south", "South", "S")]
    mixed = orders.select("id", "region").join(con.frame("regions"), left_on=[col("region") + 1], right_on=["region"])
    assert mixed.columns == ["id", "region", "region_right", "name"]


def test_explode_lengths_must_match(con):
    con.execute("CREATE TABLE pairs AS SELECT * FROM (VALUES (1, [1, 2], ['a', 'b']), (2, [3], ['x', 'y'])) v(id, n, s)")
    with pytest.raises(pintaildb.Error, match="differ in length"):
        con.frame("pairs").explode("n", "s").fetchall()


def test_reflected_operators(con, orders):
    import pintaildb.selectors as cs

    frame = orders.select("id", a=100 // (col("id") + 1), b=7 % (col("id") + 1)).sort("id")
    assert frame.fetchall() == rows(con, "SELECT id, 100 // (id + 1), 7 % (id + 1) FROM orders ORDER BY id")
    flipped = orders.select(1 - cs.by_name("qty"), 12 / cs.by_name("price")).filter(col("price") > 0).head(1)
    assert flipped.columns == ["qty", "price"]
