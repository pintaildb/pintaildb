"""Frames: queries written as method chains over typed expressions, as in Polars.

    import pintaildb
    from pintaildb.frames import col, lit

    con = pintaildb.connect()
    (con.scan_parquet("orders.parquet")
        .filter(col("status") == "shipped")
        .with_columns(total=col("price") * col("qty"))
        .group_by("region")
        .agg(revenue=col("total").sum(), orders=col("id").count())
        .sort("revenue", descending=True)
        .to_polars())

A frame reads nothing until its rows are asked for (`collect`, `to_arrow`, `to_pandas`, `to_polars`, `fetchall`,
`show`, `write_parquet`, ...). Then it turns into SQL on its connection, which `sql()` shows, and runs as that SQL
would. A string in a comparison or arithmetic is a constant (`col("a") == "x"`); a string where a column goes
(`select("a")`, `sort("a")`) is a column name.
"""

from __future__ import annotations

from pintaildb._pintaildb import (
    Expr as Expr,
    Frame as Frame,
    GroupBy as GroupBy,
    Then as Then,
    When as When,
    all as all,  # noqa: A004
    call as call,
    col as col,
    concat as concat,
    exclude as exclude,
    len as len,  # noqa: A004
    lit as lit,
    row_number as row_number,
    sql_expr as sql_expr,
    when as when,
)

__all__ = [
    "Expr",
    "Frame",
    "GroupBy",
    "Then",
    "When",
    "all",
    "call",
    "col",
    "concat",
    "exclude",
    "len",
    "lit",
    "row_number",
    "sql_expr",
    "when",
]
