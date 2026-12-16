"""The phase 2 check of pintaildb-server's Flight SQL with real clients (docs/PINTAILDB_SERVER_DESIGN.md §11): the ADBC
Flight SQL driver (arrow-go) and pyarrow.flight (Arrow C++), over TLS, against a server that compresses its results
(run.sh starts it with [flight] compression = "zstd"), so every result read here was read compressed.

    check.py <host:port> <user> <password> <ca.crt> <answers dir> <server log>

<answers dir> holds q01.parquet ... q22.parquet, the CLI's answers to TPC-H Q1-Q22 on the server's database. Prints a
line per check and exits 1 if any fails.
"""

import pathlib
import sys
import time

import adbc_driver_flightsql
import adbc_driver_flightsql.dbapi as flightsql
import pyarrow as pa
import pyarrow.flight as flight
import pyarrow.parquet as pq

address, user, password, ca, answers, server_log = sys.argv[1:7]
answers = pathlib.Path(answers)
root_certs = pathlib.Path(ca).read_text()
failed = []


def check(name, ok, detail=""):
    print(f"   {'ok  ' if ok else 'FAIL'} {name}{': ' + detail if detail else ''}")
    if not ok:
        failed.append(name)


def connect():
    return flightsql.connect(
        f"grpc+tls://{address}",
        db_kwargs={
            "username": user,
            "password": password,
            adbc_driver_flightsql.DatabaseOptions.TLS_ROOT_CERTS.value: root_certs,
            # the driver sends a table's batch as one message, and refuses one past 16 MiB unless told: up to the
            # server's [flight] max_message_mb (256)
            adbc_driver_flightsql.DatabaseOptions.WITH_MAX_MSG_SIZE.value: str(256 << 20),
        },
        autocommit=True,
    )


def same(got: pa.Table, want: pa.Table) -> str:
    """Why `got` is not `want`, or "" when it is: the same columns, types and values."""
    if got.schema.names != want.schema.names:
        return f"columns {got.schema.names} != {want.schema.names}"
    for name in want.schema.names:
        a, b = got.column(name), want.column(name)
        if a.type != b.type:
            # Parquet keeps no unsigned 64-bit or HUGEINT; compare the values when the types differ only so
            b = b.cast(a.type)
        if not a.equals(b):
            return f"column {name} differs"
    return ""


queries = {}
answer_tables = {}
for number in range(1, 23):
    answer_tables[number] = pq.read_table(answers / f"q{number:02}.parquet")

print("1. ADBC (arrow-go): TPC-H Q1-Q22 over TLS, against the CLI's answers")
with connect() as connection, connection.cursor() as cursor:
    cursor.execute("SELECT query_nr, query FROM tpch_queries() ORDER BY query_nr")
    queries = dict(cursor.fetchall())
    matched = 0
    for number, sql in queries.items():
        cursor.execute(sql)
        why = same(cursor.fetch_arrow_table(), answer_tables[number])
        if why:
            print(f"   q{number:02}: {why}")
        else:
            matched += 1
    check("TPC-H through ADBC", matched == 22, f"{matched} of 22 identical")

    # GetSchema, as ExecuteSchema asks for it: a query's schema, without running it
    schema = cursor.adbc_execute_schema("SELECT l_orderkey, l_shipdate FROM lineitem")
    check("ExecuteSchema", schema.names == ["l_orderkey", "l_shipdate"], str(schema))

    # a prepared statement with a parameter
    cursor.execute("SELECT count(*) FROM lineitem WHERE l_quantity > ?", (45,))
    (count,) = cursor.fetchone()
    cursor.execute("SELECT count(*) FROM lineitem WHERE l_quantity > 45")
    check("bound parameter", count == cursor.fetchone()[0], f"{count} rows")

    # metadata: GetInfo, GetObjects, GetTableSchema
    info = connection.adbc_get_info()
    check("GetInfo", info.get("vendor_name") == "PintailDB", f"vendor {info.get('vendor_name')!r}")
    objects = connection.adbc_get_objects(depth="tables").read_all().to_pylist()
    tables = {t["table_name"] for c in objects for s in c["catalog_db_schemas"] or [] for t in s["db_schema_tables"] or []}
    check("GetObjects", {"lineitem", "orders", "nation"} <= tables, f"{len(tables)} tables")
    table_schema = connection.adbc_get_table_schema("nation")
    check("GetTableSchema", "n_name" in table_schema.names, str(table_schema.names))

    # bulk ingest of a large table: one batch of 44 MB, sent as one message
    big = pa.table({"id": pa.array(range(2_000_000), pa.int64()), "label": pa.array(["x" * 10] * 2_000_000)})
    rows = cursor.adbc_ingest("ingested", big, mode="create")
    cursor.execute("SELECT count(*), sum(id) FROM ingested")
    check("ingest 2M rows", cursor.fetchone() == (2_000_000, sum(range(2_000_000))), f"{rows} rows")

print("2. ADBC session options")
with connect() as connection, connection.cursor() as cursor:
    cursor.execute("CREATE SCHEMA IF NOT EXISTS staging")
    cursor.execute("CREATE OR REPLACE TABLE staging.raw AS SELECT 7 AS n")
    prefix = adbc_driver_flightsql.ConnectionOptions.OPTION_SESSION_OPTION_PREFIX.value
    connection.adbc_connection.set_options(**{prefix + "schema": "staging"})
    cursor.execute("SELECT n FROM raw")
    check("session option schema", cursor.fetchone() == (7,))
    try:
        connection.adbc_current_db_schema = "main"
        cursor.execute("SELECT count(*) FROM nation")
        check("adbc_current_db_schema", cursor.fetchone() == (25,), f"now {connection.adbc_current_db_schema!r}")
    except Exception as error:  # what the driver sends for it, if not the session option
        check("adbc_current_db_schema", False, f"{type(error).__name__}: {str(error)[:200]}")

# CloseSession: closing the connection ends the server's session at once, not after session_idle_secs
before = pathlib.Path(server_log).read_text().count("session closed")
with connect() as connection, connection.cursor() as cursor:
    cursor.execute("SELECT 1")
    cursor.fetchall()
time.sleep(0.5)
after = pathlib.Path(server_log).read_text().count("session closed")
check("closing the connection ends the session", after > before, f"{after - before} session(s) closed")

print("3. pyarrow.flight (Arrow C++): login, then a large batch to ingest as one DoPut message")
client = flight.FlightClient(f"grpc+tls://{address}", tls_root_certs=root_certs.encode())
token = client.authenticate_basic_token(user, password)
options = flight.FlightCallOptions(headers=[token])


def varint(n):
    out = bytearray()
    while True:
        byte, n = n & 0x7F, n >> 7
        out.append(byte | (0x80 if n else 0))
        if not n:
            return bytes(out)


def field(number, payload: bytes):  # a length-delimited protobuf field
    return varint(number << 3 | 2) + varint(len(payload)) + payload


def number(field_number, value):  # a varint protobuf field
    return varint(field_number << 3) + varint(value)


# CommandStatementIngest {table_definition_options {if_not_exist CREATE, if_exists REPLACE}, table}, in an Any
ingest = field(1, number(1, 1) + number(2, 3)) + field(2, b"from_cpp")
command = field(1, b"type.googleapis.com/arrow.flight.protocol.sql.CommandStatementIngest") + field(2, ingest)
batch = pa.record_batch({"n": pa.array(range(3_000_000), pa.int64())})  # 24 MB, past gRPC's usual 4 MiB
writer, reader = client.do_put(flight.FlightDescriptor.for_command(command), batch.schema, options)
writer.write_batch(batch)
writer.done_writing()
reader.read()
writer.close()
with connect() as connection, connection.cursor() as cursor:
    cursor.execute("SELECT count(*) FROM from_cpp")
    (count,) = cursor.fetchone()
check("one 24 MB batch from Arrow C++", count == 3_000_000, f"{count} rows")

if failed:
    print(f"FAILED: {', '.join(failed)}")
    sys.exit(1)
print("all passed")
