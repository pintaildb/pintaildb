"""The module's default connection, and the module-level functions that run on it.

`pintaildb.sql(...)`, `pintaildb.execute(...)` and the rest call the method of the same name on a connection: the one
passed as `connection=`, or else the default connection, a connection to a database in memory that is opened the first
time it is needed (as in the C++ baseline's package, `DefaultConnectionHolder`). `connect(":default:")` gives it,
`set_default_connection` replaces it, and a default connection that was closed is replaced by a new one when it is
next needed.
"""

from __future__ import annotations

import functools
import os
import threading
from collections.abc import Callable, Iterable, Mapping, Sequence
from typing import Any, Optional, TypeVar, Union

from pintaildb._pintaildb import Connection, Frame, Notebook, Relation
from pintaildb._pintaildb import connect as _connect
from pintaildb._pintaildb import open_notebook as _open_notebook
from pintaildb.exceptions import InvalidInputException

_lock = threading.Lock()
_default: Optional[Connection] = None

_Parameters = Optional[Union[Sequence[Any], Mapping[str, Any]]]
_F = TypeVar("_F", bound=Callable[..., Any])


def connect(
    database: Union[str, "os.PathLike[str]"] = ":memory:",
    read_only: bool = False,
    config: Optional[Mapping[str, Any]] = None,
) -> Connection:
    """Opens the database at `database` (`:memory:` or an empty string for one in memory) and connects to it.

    `config` holds settings to `SET` on the connection. `":default:"` gives the module's default connection.
    """
    path = os.fspath(database)
    if path.lower() == ":default:":
        if read_only or config:
            raise InvalidInputException("Default connection fetching is only allowed without additional options")
        return default_connection()
    return _connect(path, read_only, config)


def default_connection() -> Connection:
    """The connection the module-level functions use: opened in memory the first time, and again once closed."""
    global _default
    with _lock:
        if _default is None or _default._is_closed():
            _default = _connect(":memory:")
        return _default


def set_default_connection(connection: Connection) -> None:
    """Makes `connection` the one the module-level functions use."""
    global _default
    if not isinstance(connection, Connection):
        raise TypeError(f"set_default_connection() takes a Connection, not {type(connection).__name__}")
    with _lock:
        _default = connection


def _connection(connection: Optional[Connection]) -> Connection:
    return connection if connection is not None else default_connection()


def _frame_first(call: _F) -> _F:
    """Takes the DataFrame first, or by keyword (`df=`) with the arguments after it given by position."""

    @functools.wraps(call)
    def wrapper(*args: Any, **kwargs: Any) -> Any:
        if "df" in kwargs:
            return call(kwargs.pop("df"), *args, **kwargs)
        return call(*args, **kwargs)

    return wrapper  # type: ignore[return-value]


def notebook(
    *files: Union[str, "os.PathLike[str]"],
    dir: Optional[Union[str, "os.PathLike[str]"]] = None,
    port: int = 8765,
    open_browser: bool = True,
    read_only: bool = False,
    no_stop: bool = False,
    stop_after: Optional[str] = None,
    listen: Optional[str] = None,
    connection: Optional[Connection] = None,
) -> Notebook:
    """Serves the notebook web app in the background, and opens it in the browser unless `open_browser` is false.

    `files` are a database, a notebook (`.pnb`), or both, as for the shell's `pintaildb notebook`; a notebook alone
    opens the database it was saved with. With `connection`, the notebook runs on that connection's database, and
    `files` may only name a notebook. With neither, it runs on the default connection's database.

    `dir` is the folder of notebooks, and `port` the port (a free one when it is taken). The notebook goes
    on until `stop()`, the Stop in its page or the end of the program: end a script with `wait()` to keep it open until
    then, or until Ctrl+C. With `no_stop` its page can't stop it, for a notebook that others use too. With
    `stop_after`, as "45m", "2h" or "1d", it stops when nobody has used it for that long; a query that runs, and changes
    not yet committed, keep it going.

    Only this computer reaches the notebook, unless `listen` is an address of it that others do, or "0.0.0.0" for all
    of its addresses. Whoever has the link can then read and change the database and your files, and nothing is
    encrypted: use it on a network you trust.
    """
    if files and connection is None:
        return _open_notebook(files, dir, port, open_browser, read_only, no_stop, stop_after, listen)
    if read_only:
        raise InvalidInputException("read_only is for a database file that notebook() opens, not for a connection")
    if len(files) > 1:
        raise InvalidInputException("With a connection, give at most one file: the notebook (.pnb)")
    return _connection(connection).notebook(
        *files, dir=dir, port=port, open_browser=open_browser, no_stop=no_stop, stop_after=stop_after,
        listen=listen,
    )


# Running statements and reading their results


def execute(query: str, parameters: _Parameters = None, *, connection: Optional[Connection] = None) -> Connection:
    """Runs `query` on the connection, with `parameters` for its placeholders."""
    return _connection(connection).execute(query, parameters)


def executemany(
    query: str, parameters: Iterable[_Parameters] = (), *, connection: Optional[Connection] = None
) -> Connection:
    """Runs `query` once for each set of parameters."""
    return _connection(connection).executemany(query, parameters)


def fetchone(*, connection: Optional[Connection] = None) -> Optional[tuple[Any, ...]]:
    """The next row of the connection's result, or `None` after the last."""
    return _connection(connection).fetchone()


def fetchmany(size: int = 1, *, connection: Optional[Connection] = None) -> list[tuple[Any, ...]]:
    """The next `size` rows of the connection's result."""
    return _connection(connection).fetchmany(size)


def fetchall(*, connection: Optional[Connection] = None) -> list[tuple[Any, ...]]:
    """The rows of the connection's result not fetched yet."""
    return _connection(connection).fetchall()


def fetchdf(*, connection: Optional[Connection] = None) -> Any:
    """The rows of the connection's result not fetched yet, as a pandas DataFrame."""
    return _connection(connection).fetchdf()


fetch_df = fetchdf


def description(*, connection: Optional[Connection] = None) -> Optional[list[tuple[Any, ...]]]:
    """The columns of the connection's result (PEP 249 `description`)."""
    return _connection(connection).description


def rowcount(*, connection: Optional[Connection] = None) -> int:
    """PEP 249 `rowcount` of the connection: always -1."""
    return _connection(connection).rowcount


def to_arrow_table(batch_size: int = 1000000, *, connection: Optional[Connection] = None) -> Any:
    """The rows of the connection's result not fetched yet, as a `pyarrow.Table`."""
    return _connection(connection).to_arrow_table(batch_size)


def to_arrow_reader(batch_size: int = 1000000, *, connection: Optional[Connection] = None) -> Any:
    """The rows of the connection's result not fetched yet, as a `pyarrow.RecordBatchReader`."""
    return _connection(connection).to_arrow_reader(batch_size)


def abort(*, connection: Optional[Connection] = None) -> None:
    """Drops the connection's result and stops its query; the connection stays open."""
    _connection(connection).abort()


def interrupt(*, connection: Optional[Connection] = None) -> None:
    """Stops the query running on the connection."""
    _connection(connection).interrupt()


# Transactions and the connection


def cursor(*, connection: Optional[Connection] = None) -> Connection:
    """A new connection to the same database."""
    return _connection(connection).cursor()


def begin(*, connection: Optional[Connection] = None) -> Connection:
    """Starts a transaction."""
    con = _connection(connection)
    con.begin()
    return con


def commit(*, connection: Optional[Connection] = None) -> Connection:
    """Commits the transaction."""
    con = _connection(connection)
    con.commit()
    return con


def rollback(*, connection: Optional[Connection] = None) -> Connection:
    """Rolls the transaction back."""
    con = _connection(connection)
    con.rollback()
    return con


def checkpoint(*, connection: Optional[Connection] = None) -> Connection:
    """Writes what the database holds in its write-ahead log to its file (`CHECKPOINT`)."""
    con = _connection(connection)
    con.execute("CHECKPOINT")
    return con


def close(*, connection: Optional[Connection] = None) -> None:
    """Closes the connection. A closed default connection is replaced by a new one when it is next needed."""
    _connection(connection).close()


# Python objects and functions


def register(view_name: str, python_object: object, *, connection: Optional[Connection] = None) -> Connection:
    """Makes `python_object` (a DataFrame, an Arrow object, ...) a view named `view_name`."""
    return _connection(connection).register(view_name, python_object)


def unregister(view_name: str, *, connection: Optional[Connection] = None) -> Connection:
    """Removes the view `register` made."""
    return _connection(connection).unregister(view_name)


def append(table_name: str, df: Any, *, by_name: bool = False, connection: Optional[Connection] = None) -> Connection:
    """Appends the rows of `df` to the table `table_name`."""
    return _connection(connection).append(table_name, df, by_name)


def create_function(
    name: str,
    function: Callable[..., Any],
    parameters: Optional[Sequence[Any]] = None,
    return_type: Optional[Any] = None,
    *,
    type: str = "native",
    null_handling: str = "default",
    exception_handling: str = "default",
    side_effects: bool = False,
    connection: Optional[Connection] = None,
) -> Connection:
    """Makes the Python function `function` a SQL scalar function named `name`."""
    return _connection(connection).create_function(
        name,
        function,
        parameters,
        return_type,
        type=type,
        null_handling=null_handling,
        exception_handling=exception_handling,
        side_effects=side_effects,
    )


# Relations


def sql(
    query: str, *, alias: str = "", params: Any = None, connection: Optional[Connection] = None
) -> Optional[Relation]:
    """A relation for a query; any other statement runs at once, and gives `None`. `params` are values for the
    query's parameter markers, bound each time its rows are read."""
    return _connection(connection).sql(query, alias=alias, params=params)


query = sql
from_query = sql


def query_df(
    df: Any, virtual_table_name: str, sql_query: str, *, connection: Optional[Connection] = None
) -> Optional[Relation]:
    """A relation for `sql_query`, in which `df` is named `virtual_table_name`."""
    con = _connection(connection)
    # a query finds a Python object by name in the frame that calls `sql`: this one's names are only the frame's
    scope = {"__connection": con, "__query": sql_query, virtual_table_name: df}
    result: Optional[Relation] = eval("__connection.sql(__query)", {}, scope)  # noqa: S307
    return result


def table(table_name: str, *, connection: Optional[Connection] = None) -> Relation:
    """A relation for the table `table_name`."""
    return _connection(connection).table(table_name)


def view(view_name: str, *, connection: Optional[Connection] = None) -> Relation:
    """A relation for the view `view_name`."""
    return _connection(connection).view(view_name)


def read_csv(path_or_paths: Any, *, connection: Optional[Connection] = None, **options: Any) -> Relation:
    """A relation that reads CSV files."""
    return _connection(connection).read_csv(path_or_paths, **options)


from_csv_auto = read_csv


def read_json(path_or_paths: Any, *, connection: Optional[Connection] = None, **options: Any) -> Relation:
    """A relation that reads JSON files."""
    return _connection(connection).read_json(path_or_paths, **options)


def read_parquet(path_or_paths: Any, *, connection: Optional[Connection] = None, **options: Any) -> Relation:
    """A relation that reads Parquet files."""
    return _connection(connection).read_parquet(path_or_paths, **options)


from_parquet = read_parquet


def frame(source: object, *, connection: Optional[Connection] = None) -> Frame:
    """A frame over a table or view by name, a Relation, or an Arrow-readable object (pyarrow, pandas, Polars)."""
    return _connection(connection).frame(source)


def scan_parquet(path_or_paths: Any, *, connection: Optional[Connection] = None, **options: Any) -> Frame:
    """A frame that reads Parquet files."""
    return _connection(connection).scan_parquet(path_or_paths, **options)


def scan_csv(path_or_paths: Any, *, connection: Optional[Connection] = None, **options: Any) -> Frame:
    """A frame that reads CSV files."""
    return _connection(connection).scan_csv(path_or_paths, **options)


def scan_json(path_or_paths: Any, *, connection: Optional[Connection] = None, **options: Any) -> Frame:
    """A frame that reads JSON files."""
    return _connection(connection).scan_json(path_or_paths, **options)


def from_arrow(arrow_object: object, *, connection: Optional[Connection] = None) -> Relation:
    """A relation over an Arrow object."""
    return _connection(connection).from_arrow(arrow_object)


arrow = from_arrow


def from_df(df: Any, *, connection: Optional[Connection] = None) -> Relation:
    """A relation over a pandas DataFrame."""
    return _connection(connection).from_df(df)


@_frame_first
def df(df: Any = None, *, connection: Optional[Connection] = None) -> Any:
    """A relation over a DataFrame; with no DataFrame, the connection's result as a pandas DataFrame."""
    if df is None:
        return _connection(connection).df()
    return _connection(connection).from_df(df)


@_frame_first
def filter(df: Any, filter_expr: str, *, connection: Optional[Connection] = None) -> Relation:
    """The rows of `df` for which `filter_expr` holds."""
    return from_df(df, connection=connection).filter(filter_expr)


@_frame_first
def project(df: Any, *exprs: str, connection: Optional[Connection] = None) -> Relation:
    """The expressions `exprs` over the rows of `df`."""
    return from_df(df, connection=connection).project(*exprs)


@_frame_first
def aggregate(
    df: Any,
    aggr_expr: Union[str, Sequence[str]],
    group_expr: Union[str, Sequence[str]] = "",
    *,
    connection: Optional[Connection] = None,
) -> Relation:
    """The aggregates `aggr_expr` of `df`, grouped by `group_expr`."""
    return from_df(df, connection=connection).aggregate(aggr_expr, group_expr or None)


@_frame_first
def alias(df: Any, alias: str, *, connection: Optional[Connection] = None) -> Relation:
    """A relation over `df` named `alias`."""
    return from_df(df, connection=connection).set_alias(alias)


@_frame_first
def limit(df: Any, n: int, offset: int = 0, *, connection: Optional[Connection] = None) -> Relation:
    """`n` rows of `df`, from row `offset` on."""
    return from_df(df, connection=connection).limit(n, offset)


@_frame_first
def order(df: Any, order_expr: str, *, connection: Optional[Connection] = None) -> Relation:
    """The rows of `df` ordered by `order_expr`."""
    return from_df(df, connection=connection).order(order_expr)


@_frame_first
def distinct(df: Any, *, connection: Optional[Connection] = None) -> Relation:
    """The distinct rows of `df`."""
    return from_df(df, connection=connection).distinct()


@_frame_first
def write_csv(df: Any, filename: str, *, connection: Optional[Connection] = None, **options: Any) -> None:
    """Writes the rows of `df` to the CSV file `filename`, with `Relation.write_csv`'s options."""
    from_df(df, connection=connection).write_csv(filename, **options)


__all__ = [
    "connect",
    "default_connection",
    "set_default_connection",
    "execute",
    "executemany",
    "fetchone",
    "fetchmany",
    "fetchall",
    "fetchdf",
    "fetch_df",
    "description",
    "rowcount",
    "to_arrow_table",
    "to_arrow_reader",
    "abort",
    "interrupt",
    "cursor",
    "begin",
    "commit",
    "rollback",
    "checkpoint",
    "close",
    "register",
    "unregister",
    "append",
    "create_function",
    "sql",
    "query",
    "from_query",
    "table",
    "view",
    "read_csv",
    "from_csv_auto",
    "read_json",
    "read_parquet",
    "from_parquet",
    "from_arrow",
    "arrow",
    "from_df",
    "df",
    "filter",
    "project",
    "aggregate",
    "alias",
    "limit",
    "order",
    "distinct",
    "write_csv",
    "query_df",
]
