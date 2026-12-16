# Iceberg tables

[Apache Iceberg](https://iceberg.apache.org/) is a table format for data lakes. An Iceberg table is a folder of
Parquet files together with metadata that says which of them make up the table, now and at each earlier point.
Tools such as Spark, Flink and PyIceberg write these tables; PintailDB reads them, from local folders and from
cloud storage.

Support is built in: there is nothing to install or load. PintailDB only reads Iceberg tables. See
[What is not supported](#what-is-not-supported) for the limits.

<!-- The table the examples read, warehouse/orders: three snapshots, two that add orders and one that deletes order 2. -->
<!-- doccheck: sql .system mkdir -p warehouse/orders/data warehouse/orders/metadata -->
<!-- doccheck: sql COPY (SELECT * FROM (VALUES (1::BIGINT, DATE '2026-11-01', 'DE', 120.00::DECIMAL(9,2)), (2, '2026-11-01', 'FR', 75.50), (3, '2026-11-02', 'DE', 19.99)) t(order_id, day, country, amount)) TO 'warehouse/orders/data/a.parquet' (FORMAT parquet, FIELD_IDS {order_id: 1, day: 2, country: 3, amount: 4}); -->
<!-- doccheck: sql COPY (SELECT * FROM (VALUES (4::BIGINT, DATE '2026-11-08', 'IN', 240.00::DECIMAL(9,2)), (5, '2026-11-09', 'FR', 12.25)) t(order_id, day, country, amount)) TO 'warehouse/orders/data/b.parquet' (FORMAT parquet, FIELD_IDS {order_id: 1, day: 2, country: 3, amount: 4}); -->
<!-- doccheck: sql COPY (SELECT 'warehouse/orders/data/a.parquet' AS file_path, 1::BIGINT AS pos) TO 'warehouse/orders/data/c-deletes.parquet' (FORMAT parquet, FIELD_IDS {file_path: 2147483546, pos: 2147483545}); -->
<!-- doccheck: sql COPY (SELECT 1 AS status, NULL::BIGINT AS snapshot_id, NULL::BIGINT AS sequence_number, NULL::BIGINT AS file_sequence_number, {'content': 0, 'file_path': 'warehouse/orders/data/a.parquet', 'file_format': 'PARQUET', 'record_count': 3::BIGINT, 'file_size_in_bytes': 900::BIGINT} AS data_file) TO 'warehouse/orders/metadata/m1.avro' (FORMAT avro); -->
<!-- doccheck: sql COPY (SELECT 1 AS status, NULL::BIGINT AS snapshot_id, NULL::BIGINT AS sequence_number, NULL::BIGINT AS file_sequence_number, {'content': 0, 'file_path': 'warehouse/orders/data/b.parquet', 'file_format': 'PARQUET', 'record_count': 2::BIGINT, 'file_size_in_bytes': 900::BIGINT} AS data_file) TO 'warehouse/orders/metadata/m2.avro' (FORMAT avro); -->
<!-- doccheck: sql COPY (SELECT 1 AS status, NULL::BIGINT AS snapshot_id, NULL::BIGINT AS sequence_number, NULL::BIGINT AS file_sequence_number, {'content': 1, 'file_path': 'warehouse/orders/data/c-deletes.parquet', 'file_format': 'PARQUET', 'record_count': 1::BIGINT, 'file_size_in_bytes': 900::BIGINT} AS data_file) TO 'warehouse/orders/metadata/m3.avro' (FORMAT avro); -->
<!-- doccheck: sql COPY (SELECT * FROM (VALUES ('warehouse/orders/metadata/m1.avro', 900::BIGINT, 0, 0, 1::BIGINT, 1::BIGINT, 101::BIGINT)) t(manifest_path, manifest_length, partition_spec_id, content, sequence_number, min_sequence_number, added_snapshot_id)) TO 'warehouse/orders/metadata/snap-101.avro' (FORMAT avro); -->
<!-- doccheck: sql COPY (SELECT * FROM (VALUES ('warehouse/orders/metadata/m1.avro', 900::BIGINT, 0, 0, 1::BIGINT, 1::BIGINT, 101::BIGINT), ('warehouse/orders/metadata/m2.avro', 900::BIGINT, 0, 0, 2::BIGINT, 2::BIGINT, 102::BIGINT)) t(manifest_path, manifest_length, partition_spec_id, content, sequence_number, min_sequence_number, added_snapshot_id)) TO 'warehouse/orders/metadata/snap-102.avro' (FORMAT avro); -->
<!-- doccheck: sql COPY (SELECT * FROM (VALUES ('warehouse/orders/metadata/m1.avro', 900::BIGINT, 0, 0, 1::BIGINT, 1::BIGINT, 101::BIGINT), ('warehouse/orders/metadata/m2.avro', 900::BIGINT, 0, 0, 2::BIGINT, 2::BIGINT, 102::BIGINT), ('warehouse/orders/metadata/m3.avro', 900::BIGINT, 0, 1, 3::BIGINT, 3::BIGINT, 103::BIGINT)) t(manifest_path, manifest_length, partition_spec_id, content, sequence_number, min_sequence_number, added_snapshot_id)) TO 'warehouse/orders/metadata/snap-103.avro' (FORMAT avro); -->
<!-- doccheck: sql COPY (SELECT '{"format-version":2,"table-uuid":"8f9a3e1c-0000-4000-8000-000000000001","location":"warehouse/orders","last-sequence-number":1,"last-updated-ms":1793642400000,"last-column-id":4,"current-schema-id":0,"schemas":[{"type":"struct","schema-id":0,"fields":[{"id":1,"name":"order_id","required":false,"type":"long"},{"id":2,"name":"day","required":false,"type":"date"},{"id":3,"name":"country","required":false,"type":"string"},{"id":4,"name":"amount","required":false,"type":"decimal(9, 2)"}]}],"default-spec-id":0,"partition-specs":[{"spec-id":0,"fields":[]}],"last-partition-id":999,"default-sort-order-id":0,"sort-orders":[{"order-id":0,"fields":[]}],"properties":{},"current-snapshot-id":101,"refs":{"main":{"snapshot-id":101,"type":"branch"}},"snapshots":[{"snapshot-id":101,"sequence-number":1,"timestamp-ms":1793642400000,"schema-id":0,"manifest-list":"warehouse/orders/metadata/snap-101.avro","summary":{"operation":"append"}}],"snapshot-log":[{"snapshot-id":101,"timestamp-ms":1793642400000}]}') TO 'warehouse/orders/metadata/v1.metadata.json' (FORMAT csv, HEADER false, QUOTE '', ESCAPE '', DELIMITER '|'); -->
<!-- doccheck: sql COPY (SELECT '{"format-version":2,"table-uuid":"8f9a3e1c-0000-4000-8000-000000000001","location":"warehouse/orders","last-sequence-number":2,"last-updated-ms":1794247200000,"last-column-id":4,"current-schema-id":0,"schemas":[{"type":"struct","schema-id":0,"fields":[{"id":1,"name":"order_id","required":false,"type":"long"},{"id":2,"name":"day","required":false,"type":"date"},{"id":3,"name":"country","required":false,"type":"string"},{"id":4,"name":"amount","required":false,"type":"decimal(9, 2)"}]}],"default-spec-id":0,"partition-specs":[{"spec-id":0,"fields":[]}],"last-partition-id":999,"default-sort-order-id":0,"sort-orders":[{"order-id":0,"fields":[]}],"properties":{},"current-snapshot-id":102,"refs":{"main":{"snapshot-id":102,"type":"branch"}},"snapshots":[{"snapshot-id":101,"sequence-number":1,"timestamp-ms":1793642400000,"schema-id":0,"manifest-list":"warehouse/orders/metadata/snap-101.avro","summary":{"operation":"append"}},{"snapshot-id":102,"sequence-number":2,"timestamp-ms":1794247200000,"schema-id":0,"manifest-list":"warehouse/orders/metadata/snap-102.avro","summary":{"operation":"append"},"parent-snapshot-id":101}],"snapshot-log":[{"snapshot-id":101,"timestamp-ms":1793642400000},{"snapshot-id":102,"timestamp-ms":1794247200000}]}') TO 'warehouse/orders/metadata/v2.metadata.json' (FORMAT csv, HEADER false, QUOTE '', ESCAPE '', DELIMITER '|'); -->
<!-- doccheck: sql COPY (SELECT '{"format-version":2,"table-uuid":"8f9a3e1c-0000-4000-8000-000000000001","location":"warehouse/orders","last-sequence-number":3,"last-updated-ms":1794852000000,"last-column-id":4,"current-schema-id":0,"schemas":[{"type":"struct","schema-id":0,"fields":[{"id":1,"name":"order_id","required":false,"type":"long"},{"id":2,"name":"day","required":false,"type":"date"},{"id":3,"name":"country","required":false,"type":"string"},{"id":4,"name":"amount","required":false,"type":"decimal(9, 2)"}]}],"default-spec-id":0,"partition-specs":[{"spec-id":0,"fields":[]}],"last-partition-id":999,"default-sort-order-id":0,"sort-orders":[{"order-id":0,"fields":[]}],"properties":{},"current-snapshot-id":103,"refs":{"main":{"snapshot-id":103,"type":"branch"}},"snapshots":[{"snapshot-id":101,"sequence-number":1,"timestamp-ms":1793642400000,"schema-id":0,"manifest-list":"warehouse/orders/metadata/snap-101.avro","summary":{"operation":"append"}},{"snapshot-id":102,"sequence-number":2,"timestamp-ms":1794247200000,"schema-id":0,"manifest-list":"warehouse/orders/metadata/snap-102.avro","summary":{"operation":"append"},"parent-snapshot-id":101},{"snapshot-id":103,"sequence-number":3,"timestamp-ms":1794852000000,"schema-id":0,"manifest-list":"warehouse/orders/metadata/snap-103.avro","summary":{"operation":"delete"},"parent-snapshot-id":102}],"snapshot-log":[{"snapshot-id":101,"timestamp-ms":1793642400000},{"snapshot-id":102,"timestamp-ms":1794247200000},{"snapshot-id":103,"timestamp-ms":1794852000000}]}') TO 'warehouse/orders/metadata/v3.metadata.json' (FORMAT csv, HEADER false, QUOTE '', ESCAPE '', DELIMITER '|'); -->
<!-- doccheck: sql COPY (SELECT '3') TO 'warehouse/orders/metadata/version-hint.text' (FORMAT csv, HEADER false, QUOTE '', ESCAPE '', DELIMITER '|'); -->

## Read a table

Give `iceberg_scan` the folder of the table, the one that holds `metadata` and `data`. The examples on this page
read a small table of orders in the folder `warehouse/orders`; put the path of your own table in its place.

```sql
SELECT * FROM iceberg_scan('warehouse/orders') ORDER BY order_id;
```

```text
┌──────────┬────────────┬─────────┬──────────────┐
│ order_id │    day     │ country │    amount    │
│  int64   │    date    │ varchar │ decimal(9,2) │
├──────────┼────────────┼─────────┼──────────────┤
│        1 │ 2026-11-01 │ DE      │       120.00 │
│        3 │ 2026-11-02 │ DE      │        19.99 │
│        4 │ 2026-11-08 │ IN      │       240.00 │
│        5 │ 2026-11-09 │ FR      │        12.25 │
└──────────┴────────────┴─────────┴──────────────┘
```

Order 2 is missing because it was deleted from the table. Its row is still in a Parquet file, and the metadata
says to leave it out. That is why you should read an Iceberg table with `iceberg_scan`, and not its Parquet files
with `read_parquet`, which would also return deleted rows and files that are no longer part of the table.

The result is like any other table, so you can filter, join and aggregate it:

```sql
SELECT country, count(*) AS orders, sum(amount) AS total
FROM iceberg_scan('warehouse/orders')
GROUP BY country
ORDER BY country;
```

```text
┌─────────┬────────┬───────────────┐
│ country │ orders │     total     │
│ varchar │ int64  │ decimal(38,2) │
├─────────┼────────┼───────────────┤
│ DE      │      2 │        139.99 │
│ FR      │      1 │         12.25 │
│ IN      │      1 │        240.00 │
└─────────┴────────┴───────────────┘
```

To use a shorter name, create a view. It reads the table again for each query, so it sees new data:

```sql
CREATE VIEW orders AS SELECT * FROM iceberg_scan('warehouse/orders');
SELECT max(amount) FROM orders;
```

```text
┌──────────────┐
│ max(amount)  │
│ decimal(9,2) │
├──────────────┤
│       240.00 │
└──────────────┘
```

To keep a copy in your database instead, use `CREATE TABLE ... AS`.

### Tables in cloud storage

A path can be a URL of any store PintailDB reads from. Create a secret with your credentials first, as
[Remote files and secrets](remote.md) describes:

```sql,no-run
CREATE SECRET (TYPE s3, PROVIDER credential_chain);
SELECT count(*) FROM iceberg_scan('s3://my-bucket/warehouse/orders');
```

## Time travel

Each change to an Iceberg table makes a new *snapshot*, and the older ones stay readable until they are expired by
the tool that maintains the table. `iceberg_snapshots` lists them:

```sql
SELECT snapshot_id, timestamp_ms, operation
FROM iceberg_snapshots('warehouse/orders');
```

```text
┌─────────────┬─────────────────────┬───────────┐
│ snapshot_id │    timestamp_ms     │ operation │
│   uint64    │    timestamp_ms     │  varchar  │
├─────────────┼─────────────────────┼───────────┤
│         101 │ 2026-11-02 18:00:00 │ append    │
│         102 │ 2026-11-09 18:00:00 │ append    │
│         103 │ 2026-11-16 18:00:00 │ delete    │
└─────────────┴─────────────────────┴───────────┘
```

To read the table as it was, name a snapshot by its ID:

```sql
SELECT count(*) AS orders
FROM iceberg_scan('warehouse/orders', snapshot_from_id = 102);
```

```text
┌────────┐
│ orders │
│ int64  │
├────────┤
│      5 │
└────────┘
```

Or give a time, in UTC, to read the snapshot that was current then:

```sql
SELECT count(*) AS orders
FROM iceberg_scan(
    'warehouse/orders',
    snapshot_from_timestamp = TIMESTAMP '2026-11-05 00:00:00'
);
```

```text
┌────────┐
│ orders │
│ int64  │
├────────┤
│      3 │
└────────┘
```

A time before the first snapshot is an error, and so is one in the future. You can give an ID or a time, not both.

Two snapshots in one query show what changed between them. These are the orders that were in snapshot 102 and are
gone now:

```sql
SELECT * FROM iceberg_scan('warehouse/orders', snapshot_from_id = 102)
EXCEPT
SELECT * FROM iceberg_scan('warehouse/orders');
```

```text
┌──────────┬────────────┬─────────┬──────────────┐
│ order_id │    day     │ country │    amount    │
│  int64   │    date    │ varchar │ decimal(9,2) │
├──────────┼────────────┼─────────┼──────────────┤
│        2 │ 2026-11-01 │ FR      │        75.50 │
└──────────┴────────────┴─────────┴──────────────┘
```

## Which version is read

The state of a table is in a file in its `metadata` folder, with a new file for each change: `v1.metadata.json`,
`v2.metadata.json` and so on. Some tools also write `version-hint.text`, which holds the number of the current one.
With that file, the folder of the table is all `iceberg_scan` needs.

Many tables have no `version-hint.text`, because a catalog keeps track of the current version. This is what you get
then:

<!-- doccheck: sql .system rm warehouse/orders/metadata/version-hint.text -->
```sql
SELECT count(*) AS orders FROM iceberg_scan('warehouse/orders');
```

```text
Invalid Configuration Error: Failed to read iceberg table. No version was provided and no version-hint could be found, globbing the filesystem to locate the latest version is disabled by default as this is considered unsafe and could result in reading uncommitted data. To enable this use 'SET unsafe_enable_version_guessing = true;'
```

There are three ways to solve it. The safest is to name the metadata file itself, if your catalog tells you which
one is current:

```sql
SELECT count(*) AS orders
FROM iceberg_scan('warehouse/orders/metadata/v3.metadata.json');
```

```text
┌────────┐
│ orders │
│ int64  │
├────────┤
│      4 │
└────────┘
```

Or name the version, which is the part of the file's name before `.metadata.json`. A `v` in front can be left out:

```sql
SELECT count(*) AS orders FROM iceberg_scan('warehouse/orders', version = 3);
```

```text
┌────────┐
│ orders │
│ int64  │
├────────┤
│      4 │
└────────┘
```

Or let PintailDB guess. It takes the metadata file whose name sorts last. That can be a version whose change was
never committed, or one that is not the newest, so use this only where that does not matter:

```sql
SET unsafe_enable_version_guessing = true;
SELECT count(*) AS orders FROM iceberg_scan('warehouse/orders');
```

```text
┌────────┐
│ orders │
│ int64  │
├────────┤
│      4 │
└────────┘
```

<!-- doccheck: sql SET unsafe_enable_version_guessing = false; -->
<!-- doccheck: sql COPY (SELECT '3') TO 'warehouse/orders/metadata/version-hint.text' (FORMAT csv, HEADER false, QUOTE '', ESCAPE '', DELIMITER '|'); -->

## Options

`iceberg_scan` takes these named parameters:

| Parameter | Type | Default | Meaning |
|---|---|---|---|
| `snapshot_from_id` | UBIGINT | | Read the snapshot with this ID |
| `snapshot_from_timestamp` | TIMESTAMP | | Read the snapshot that was current at this time |
| `version` | VARCHAR or a number | from `version-hint.text` | The version of the metadata to read; `'?'` guesses it for this query |
| `allow_moved_paths` | BOOLEAN | `false` | Look for the files under the path you give, not where the metadata says they are |
| `metadata_compression_codec` | VARCHAR | `none` | `gzip` if the metadata files are compressed |
| `version_name_format` | VARCHAR | `v%s%s.metadata.json,%s%s.metadata.json` | How the metadata files are named: the first `%s` is the version, the second the suffix of compressed files |

Iceberg metadata holds the full path of every file. If you copied a table, for example from a bucket to your
computer, those paths still point to the old place, and reading it fails with `Cannot open file`. Set
`allow_moved_paths`:

<!-- doccheck: sql .system mv warehouse copy -->
```sql
SELECT count(*) AS orders
FROM iceberg_scan('copy/orders', allow_moved_paths = true);
```

```text
┌────────┐
│ orders │
│ int64  │
├────────┤
│      4 │
└────────┘
```

<!-- doccheck: sql .system mv copy warehouse -->

## Look at the metadata

These functions show what is in a table's metadata. They take the path of the table and the options above, except
that only `iceberg_metadata`, `iceberg_manifests` and `iceberg_files` take a snapshot.

| Function | One row for each |
|---|---|
| `iceberg_snapshots` | snapshot: its ID, parent, time, operation and summary |
| `iceberg_history` | time a snapshot became the current one |
| `iceberg_refs` | branch and tag, with the snapshot it points to |
| `iceberg_partition_specs` | field the table is or was partitioned by |
| `iceberg_manifests` | manifest (a list of files) of the snapshot |
| `iceberg_metadata` | data or delete file, with its manifest and row count |
| `iceberg_files` | data or delete file, with its size and column statistics |

For example, the files of the current snapshot:

```sql
SELECT content, file_path, record_count
FROM iceberg_metadata('warehouse/orders');
```

```text
┌──────────────────┬─────────────────────────────────────────┬──────────────┐
│     content      │                file_path                │ record_count │
│     varchar      │                 varchar                 │    int64     │
├──────────────────┼─────────────────────────────────────────┼──────────────┤
│ DATA             │ warehouse/orders/data/a.parquet         │            3 │
│ DATA             │ warehouse/orders/data/b.parquet         │            2 │
│ POSITION_DELETES │ warehouse/orders/data/c-deletes.parquet │            1 │
└──────────────────┴─────────────────────────────────────────┴──────────────┘
```

The last file holds the delete: one row, which marks one row of `a.parquet` as deleted.

## Performance

The metadata has the smallest and largest value of the columns in each file, and the values of the columns the table
is partitioned by. PintailDB uses both to skip files that cannot match the `WHERE` clause, without opening them.

Skipping by partition works when `iceberg_scan` is the only table in the `FROM` clause and the filter is in the same
`SELECT`, as a comparison of a column with a constant. A filter on a view does not do it. To join a large partitioned
table, filter it in a subquery first:

```sql,no-run
SELECT c.name, o.amount
FROM (
    SELECT *
    FROM iceberg_scan('s3://my-bucket/warehouse/orders')
    WHERE day >= DATE '2026-11-01'
) o
JOIN customers c ON c.id = o.customer_id;
```

## What is not supported

- **Writing.** To give data to a tool that reads Iceberg, write [Parquet files](parquet.md) and add them to a table
  with that tool.
- **Catalogs.** `ATTACH` does not connect to an Iceberg catalog (REST, AWS Glue or S3 Tables). Get the path of the
  table's metadata file from the catalog, and pass it to `iceberg_scan`.
- **Data files that are not Parquet.** Tables with ORC or Avro data files give an error.

PintailDB reads Iceberg format versions 1, 2 and 3, with changed schemas (added, renamed and widened columns) and
all three kinds of deletes: position deletes, equality deletes and deletion vectors.
