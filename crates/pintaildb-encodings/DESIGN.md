# pintaildb-encodings: design

For people working on the crate. To use it, see [`README.md`](README.md).

Lets the CSV reader decode files in encodings beyond its own UTF-8, Latin-1 and UTF-16: Shift-JIS, GBK, Big5,
EUC-JP, KOI8-R, the Windows and IBM code pages and the rest of ICU's conversion tables, as
`read_csv('f.csv', encoding = 'shift_jis')`. It also adds the table function `pintaildb_encodings()`, which lists
every encoding name the reader accepts with the longest byte sequence each decodes, the most UTF-8 bytes it gives
for one, and how many sequences it maps. `register` hands the decoder to `pintaildb-core`'s CSV reader through the
`ExternalEncodings` hook (`register_external_encodings`, once per process) and adds `pintaildb_encodings()` to the
database's functions; `pintaildb-database` calls it on every new database when its `encodings` feature is on.

## How a file is decoded

```
read_csv(encoding = 'name')
  │  pintaildb-core: not utf-8 / latin-1 / utf-16 → ExternalEncodings::decode(name, whole file)
  ▼
find(name)            case-insensitive binary search in NAMES → table index
  ▼
table(index)          first use: unpack data/tables.zst, parse that table, keep it (OnceLock)
  ▼
Table::decode         at each byte: the longest mapped sequence (2–4 bytes) starting there,
                      else the single-byte mapping, else the byte passed through as it is
  ▼
UTF-8 bytes ──► the CSV reader, which checks them as UTF-8
```

## Design

**The conversion tables are data, not code.** All tables live in `data/tables.zst`, one zstd frame of about
260 KB that unpacks to about 6.8 MB, embedded with `include_bytes!`. `src/generated.rs` says where each table
starts, its sizes, and which names (with their aliases) refer to it, so 1348 names share 692 tables. Inside the frame
each table is delta-encoded LEB128 varints. Compressing all tables as one frame with a long window, rather than
each on its own, pays because related code pages are much alike.

**Nothing is unpacked until it is used.** A process that never reads a file in, say, Big5 never builds the Big5
table. The first file read in an encoding unpacks the frame and parses that one table into lookup arrays: a
256-entry array for single bytes, a lead-byte flag array, and sorted `(sequence, char)` lists for 2-, 3- and 4-byte
sequences searched by binary search. The table is then kept for the life of the process.

**Undecodable bytes are left for the reader to report.** A byte that no sequence of the table maps is copied to the
output unchanged. The CSV reader's UTF-8 check then reports it, instead of this crate inventing a replacement
character.

## Where to add things

| To add | Start in |
|---|---|
| an encoding or an alias | regenerate with `tools/generate.py`, which rewrites `data/tables.zst` and `src/generated.rs`; don't edit either by hand |
| a change to how bytes are matched | `Table::decode` in `src/lib.rs` |

## Files

Every file of the crate, with what it holds.

| File | What it does |
|---|---|
| `src/lib.rs` | `register`: installs the `ExternalEncodings` hook for the CSV reader and adds `pintaildb_encodings()`; `Table::parse` / `decode`, the name lookup (`find`) and the lazily filled table cache |
| `src/generated.rs` | generated, do not edit: `UNPACKED_SIZE`, `TABLES` (offset, length and sizes of each table) and `NAMES` (every encoding name with its table index) |
| `data/tables.zst` | the conversion tables, one after the other, compressed as one zstd frame |
| `tools/generate.py` | builds `data/tables.zst` and `src/generated.rs` from a checkout of generated ICU code-page maps; its docstring describes the table format |
