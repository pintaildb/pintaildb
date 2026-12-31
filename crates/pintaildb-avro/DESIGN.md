# pintaildb-avro: design

For people working on the crate. To use it, see [`README.md`](README.md).

Apache Avro files for PintailDB. It adds the table functions `read_avro` (one file, a list or a glob, with
`filename`, `union_by_name`, `hive_partitioning`, `schema` and the other multi-file options), `read_single_avro_file`
and `avro_metadata`; a replacement scan so a query can name a file ending in `.avro` or `.avro.gz` directly
(`FROM 'events.avro'`); and the copy function `avro` for `COPY ... TO ... (FORMAT avro)` (options `CODEC`,
`ROOT_NAME`, `FIELD_IDS`, `METADATA`, `SANITIZE_FIELD_NAMES`) and `COPY ... FROM`. It reads and writes the Avro
object container format itself, with the null, deflate, snappy, zstandard and bzip2 codecs. `pintaildb-database` registers
it on every new database when built with the `avro` feature; from Rust, `AvroReader` reads the chunks of one file.
It builds on `pintaildb-core`'s function registry and file system and `pintaildb-common`'s vectors.

## How a file is read

```
path ──► AvroFile::open      whole file through the engine's file system (local, HTTP, S3, ...)
           │                 and the external file cache; header: magic, metadata, sync marker
           │  avro.schema ──► Schema::parse ──► types::transform_schema ──► SQL columns (Node tree)
           ▼
         block_at(offset)    row count, size, sync marker checked
           │  Codec::decompress (null: the file's bytes as they are)
           ▼
         per projected column: ColumnDecoder::decode ──► typed buffers
         per skipped column:   Skip::skip            ──► bytes passed over
           │  2048 rows
           ▼
         ColumnDecoder::finish ──► Vector ──► DataChunk
```

## Design

**Decoders write straight into typed vectors.** `types.rs` turns the schema into a tree of `Node`s that keeps both
the SQL type and the Avro encoding of each value. `decode.rs` builds one `ColumnDecoder` per projected column from
that tree: primitives, decimals, enums, strings, records (STRUCT), arrays (LIST), maps (MAP), and unions. Each
decoder reads its values from the block's bytes into a typed buffer and hands back a `Vector` when the chunk is
full. No `Value` is made per row.

**Columns nobody reads are skipped, not decoded.** The scan reads only the columns the query projects. For every
other field the reader keeps a `Skip`, which steps over the value's bytes (fixed sizes, varints, length-prefixed
bytes, nested records, and whole array or map blocks when they carry their byte size) without building anything.

**Unions are kept small.** A union of NULL and one other type, the usual way Avro spells a nullable field, is read
as that type with NULLs (`CollapsedUnionDecoder`); a wider union becomes a UNION column. A record nested in itself is
an error, as it has no finite SQL type.

**Files are read whole, then block by block.** `AvroFile::open` reads the file through the engine's file system,
so remote paths work, and through the database's external file cache when there is one. Blocks are found by their
header and checked against the file's sync marker; an uncompressed block is decoded in place, a compressed one is
decompressed first. Snappy blocks are checked against their CRC32. `read_avro` over several files reads them one
after another, mapping each file's columns to the scan's by name.

**Writing makes one block per chunk.** `write.rs` derives an Avro schema from the column types (with field ids and
key/value metadata when asked), writes the header, and encodes each incoming chunk row by row into one block,
compressed with the chosen codec. A COPY that fails removes the local file it was writing.

## Where to add things

| To add | Start in |
|---|---|
| a logical type | `Logical` in `src/schema.rs`, its `Node` in `src/types.rs`, a decoder in `src/decode.rs` and its writer in `src/write.rs` |
| a codec | `Codec` in `src/container.rs` (`from_name`, decompress and compress) |
| a `read_avro` option | `read_avro_named_parameters` and `ReadAvro` in `src/read.rs` |
| a COPY TO option | `CopyOptions` in `src/write.rs` |

## Files

Every source file, with what it holds.

| File | What it does |
|---|---|
| `src/lib.rs` | `register`: adds the table functions, the `.avro` replacement scan (`replacement_scan`) and the copy function (`copy_function`); `read_avro_function` builds the `read_avro` set |
| `src/container.rs` | the object container file: `MAGIC`, the header (`header`, metadata, sync marker), `Block` / `BlockInfo` / `AvroFile` for reading blocks, `Codec` for compressing and decompressing them, and the varint writers `write_long` / `write_bytes` |
| `src/schema.rs` | `Schema`, `Field`, `Logical`: the Avro schema parsed from the JSON a file stores under `avro.schema`, including field ids and the map-as-array form |
| `src/types.rs` | `transform_schema`, `transform_column`, `Node`, `AvroColumn`: the SQL type each schema node is read as |
| `src/decode.rs` | `ColumnDecoder`, `create_decoder`, `Cursor`, `Skip`: one decoder per column that reads values from a block's bytes into typed buffers, and the skipping of unread fields |
| `src/read.rs` | `AvroReader` (the chunks of one file), and the table functions `ReadAvro` (`read_avro`, with `filename`, `file_row_number`, `union_by_name`, `hive_partitioning`, `schema`, ...), `ReadSingleAvroFile` and `AvroMetadata` |
| `src/write.rs` | `WriteAvro`, `WriteAvroBound`: `COPY ... TO ... (FORMAT avro)`, the schema of the rows and one block per chunk |
