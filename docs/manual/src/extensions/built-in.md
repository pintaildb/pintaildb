# Built-in extensions

Features that many databases ship as separate extensions are part of PintailDB itself: reading files over HTTP
and from cloud storage, Excel and Avro files, SQLite databases, Iceberg tables, text encodings, network addresses, full-text
search and the benchmark generators. They are compiled into the shell, the Python package and the libraries, so there is
nothing to download or install, and they work offline.

This page lists them, and covers the three that have no page of their own elsewhere in the manual: full-text
search, the `INET` type and text encodings. To add features of your own, see
[Writing an extension](writing.md).

## What is built in

| Name | What it adds | Where it is described |
|---|---|---|
| `parquet` | `read_parquet`, `COPY ... (FORMAT parquet)`, Parquet metadata functions | [Parquet](../data/parquet.md) |
| `json` | the `JSON` type, `read_json`, the JSON functions | [JSON files](../data/json.md), [JSON functions](../functions/json.md) |
| `httpfs` | `http://`, `https://`, `s3://`, `gs://` and `r2://` paths, secrets | [Remote files and secrets](../data/remote.md) |
| `aws` | the AWS credential chain and `load_aws_credentials` | [The AWS credential chain](../data/remote.md#the-aws-credential-chain) |
| `azure` | `az://`, `azure://` and `abfss://` paths | [Azure Blob Storage](../data/remote.md#azure-blob-storage) |
| `excel` | `read_xlsx`, `COPY ... (FORMAT xlsx)`, `text` | [Excel and Avro](../data/excel-avro.md) |
| `avro` | `read_avro`, `COPY ... (FORMAT avro)` | [Excel and Avro](../data/excel-avro.md#avro) |
| `sqlite` | `ATTACH` of SQLite databases, `sqlite_scan` | [SQLite databases](../data/sqlite.md) |
| `iceberg` | `iceberg_scan` and the Iceberg metadata functions | [Iceberg tables](../data/iceberg.md) |
| `encodings` | `read_csv` of files in about a thousand encodings | [Text encodings](#text-encodings) below |
| `inet` | the `INET` type for IP addresses, `html_escape`, `html_unescape` | [IP addresses](#ip-addresses-inet) below |
| `fts` | full-text search indexes and `stem` | [Full-text search](#full-text-search) below |
| `tpch`, `tpcds` | the TPC-H and TPC-DS generators, queries and answers | [Benchmarks](../more/benchmarks.md) |

## LOAD and INSTALL

`LOAD name` and `INSTALL name` with the name of a built-in extension succeed and do nothing, since the
extension is there already. That keeps scripts written for systems where extensions are separate working
unchanged:

```sql
INSTALL httpfs;
LOAD httpfs;
LOAD fts;
```

There are two exceptions, `azure` and `iceberg`: their settings, such as `azure_storage_connection_string`, are
listed in `pintaildb_settings()` only once you run `LOAD azure` or `LOAD iceberg`.

A name that is not built in is an error: PintailDB does not download extensions. To load an extension of
your own from a file, give the file's path:

```sql,no-run
LOAD 'extensions/textstats.pintaildb_extension';
```

A name with a `/` or `\`, or one that ends in `.pintaildb_extension`, is read as a path. An unsigned extension
file needs the setting `allow_unsigned_extensions`, or the shell's `-unsigned` flag; a signed one loads when its key
is in `trusted_extension_keys`. See [Writing an extension](writing.md#load-it) and [Sign it](writing.md#sign-it) for
the details.

## Full-text search

A full-text index lets you search the text of a table for words, and ranks the rows by how well they match,
with the BM25 measure search engines use. Words are reduced to their stem first, so a search for "run" also
finds "running" and "runs".

Create the index with `PRAGMA create_fts_index`, giving the table, the column that identifies each row, and
the text columns to index (or `'*'` for all `VARCHAR` columns):

```sql
CREATE TABLE articles (id INTEGER, title VARCHAR, body VARCHAR);
INSERT INTO articles VALUES
    (1, 'Fox sightings', 'A quick brown fox jumps over the sleeping dog'),
    (2, 'Lazy afternoons', 'Dogs sleep all day in the sun'),
    (3, 'Running wild', 'Foxes and dogs are running through the fields'),
    (4, 'Garden notes', 'The roses are blooming early this year');
PRAGMA create_fts_index('articles', 'id', 'title', 'body');
```

The index lives in a new schema, `fts_main_articles` (`fts_` followed by the table's schema and name), with
its own tables and a macro `match_bm25(id, query)`. The macro gives the score of a row, or NULL if the row
does not match:

```sql
SELECT id, title, round(fts_main_articles.match_bm25(id, 'fox'), 3) AS score
FROM articles
WHERE score IS NOT NULL
ORDER BY score DESC;
```

```text
┌───────┬───────────────┬────────┐
│  id   │     title     │ score  │
│ int32 │    varchar    │ double │
├───────┼───────────────┼────────┤
│     1 │ Fox sightings │  0.397 │
│     3 │ Running wild  │  0.315 │
└───────┴───────────────┴────────┘
```

`match_bm25` takes these named parameters:

| Parameter | Default | What it does |
|---|---|---|
| `fields` | all indexed columns | search only these columns, as a comma-separated string: `fields := 'title'` |
| `conjunctive` | `false` | with `true`, a row must contain every word of the query, not just one |
| `k` | `1.2` | how quickly repeats of a word stop adding to the score |
| `b` | `0.75` | how much a long text is penalised against a short one, from 0 (none) to 1 |

```sql
SELECT id, title
FROM articles
WHERE fts_main_articles.match_bm25(
    id, 'dog run', conjunctive := true
) IS NOT NULL;
```

```text
┌───────┬──────────────┐
│  id   │    title     │
│ int32 │   varchar    │
├───────┼──────────────┤
│     3 │ Running wild │
└───────┴──────────────┘
```

```sql
SELECT id, title FROM articles
WHERE fts_main_articles.match_bm25(id, 'fox', fields := 'title') IS NOT NULL;
```

```text
┌───────┬───────────────┐
│  id   │     title     │
│ int32 │    varchar    │
├───────┼───────────────┤
│     1 │ Fox sightings │
└───────┴───────────────┘
```

### Index options

`create_fts_index` takes these named options after the columns, written `name = value`, as in
`PRAGMA create_fts_index('articles', 'id', 'body', stemmer = 'english', overwrite = true)`:

| Option | Default | What it does |
|---|---|---|
| `stemmer` | `'porter'` | how words are reduced: `'porter'`, a language such as `'english'`, `'german'` or `'french'`, or `'none'` |
| `stopwords` | `'english'` | words left out of the index: `'english'` (571 common words), `'none'`, or the name of a table with one `VARCHAR` column of words |
| `ignore` | punctuation and digits | a regular expression; the characters it matches are removed |
| `strip_accents` | `true` | remove accents, so that "café" matches "cafe" |
| `lower` | `true` | ignore case |
| `overwrite` | `false` | replace an existing index on the table |
| `incremental` | `false` | keep the index up to date as rows are inserted, updated and deleted |

### Keeping the index up to date

By default, the index is a snapshot: rows inserted after it was made are not found until you build it again
with `overwrite = true`. With `incremental = true`, triggers update the index with every change to the
table. The id column of the table then has to be `NOT NULL`:

```sql
CREATE TABLE notes (id INTEGER NOT NULL, body VARCHAR);
INSERT INTO notes VALUES (1, 'Buy milk and eggs');
PRAGMA create_fts_index('notes', 'id', 'body', incremental = true);
INSERT INTO notes VALUES (2, 'Eggs for the cake');
SELECT id, body
FROM notes
WHERE fts_main_notes.match_bm25(id, 'egg') IS NOT NULL
ORDER BY id;
```

```text
┌───────┬───────────────────┐
│  id   │       body        │
│ int32 │      varchar      │
├───────┼───────────────────┤
│     1 │ Buy milk and eggs │
│     2 │ Eggs for the cake │
└───────┴───────────────────┘
```

`PRAGMA drop_fts_index('articles')` removes an index and its schema.

### Stemming on its own

`stem(word, stemmer)` gives the stem of one word, with any of the stemmers above:

```sql
SELECT stem('running', 'english') AS english,
       stem('connections', 'porter') AS porter,
       stem('Häuser', 'german') AS german;
```

```text
┌─────────┬─────────┬─────────┐
│ english │ porter  │ german  │
│ varchar │ varchar │ varchar │
├─────────┼─────────┼─────────┤
│ run     │ connect │ Haus    │
└─────────┴─────────┴─────────┘
```

## IP addresses (INET)

The `INET` type holds an IPv4 or IPv6 address, with an optional network prefix length (`/24`). Cast text
to it, and use these functions on it:

| Function | Result |
|---|---|
| `host(inet)` | the address as text, without the prefix |
| `family(inet)` | `4` or `6` |
| `netmask(inet)` | the network mask |
| `network(inet)` | the network: the address with the host bits cleared |
| `broadcast(inet)` | the broadcast address of the network |
| `inet + n`, `inet - n` | the address `n` further on or back |
| `a <<= b` | `a` is within network `b`, or equal to it |
| `a >>= b` | `a` contains `b`, or is equal to it |

```sql
SELECT '192.168.1.5/24'::INET AS address, host(address), family(address),
       network(address), broadcast(address), address + 10 AS later;
```

```text
┌────────────────┬───────────────┬───────────────────┬──────────────────┬────────────────────┬─────────────────┐
│    address     │ host(address) │ "family"(address) │ network(address) │ broadcast(address) │      later      │
│      inet      │    varchar    │       uint8       │       inet       │        inet        │      inet       │
├────────────────┼───────────────┼───────────────────┼──────────────────┼────────────────────┼─────────────────┤
│ 192.168.1.5/24 │ 192.168.1.5   │                 4 │ 192.168.1.0/24   │ 192.168.1.255/24   │ 192.168.1.15/24 │
└────────────────┴───────────────┴───────────────────┴──────────────────┴────────────────────┴─────────────────┘
```

```sql
SELECT '10.1.2.3'::INET <<= '10.0.0.0/8'::INET AS in_private_range,
       family('2001:db8::1'::INET) AS v6;
```

```text
┌──────────────────┬───────┐
│ in_private_range │  v6   │
│     boolean      │ uint8 │
├──────────────────┼───────┤
│ true             │     6 │
└──────────────────┴───────┘
```

The same extension adds `html_escape(text)` and `html_unescape(text)`, which convert the characters that
are special in HTML to and from their entities. `html_escape(text, false)` leaves quotes as they are.

```sql
SELECT html_escape('<b>Fish & "Chips"</b>') AS escaped,
       html_unescape('&lt;i&gt; &amp; &copy;') AS plain;
```

```text
┌─────────────────────────────────────────────────┬─────────┐
│                     escaped                     │  plain  │
│                     varchar                     │ varchar │
├─────────────────────────────────────────────────┼─────────┤
│ &lt;b&gt;Fish &amp; &quot;Chips&quot;&lt;/b&gt; │ <i> & © │
└─────────────────────────────────────────────────┴─────────┘
```

## Text encodings

PintailDB works in UTF-8, and `read_csv` reads UTF-8, UTF-16 and Latin-1 files on its own. The `encodings`
extension adds hundreds more: the Windows code pages, Shift-JIS, EUC-KR, GBK, Big5, KOI8-R and the
rest of the ICU library's tables. Give the file's encoding with the `encoding` option:

```bash,run
printf 'word,meaning\n\x93\xfa\x96\x7b,Japan\n' > japanese.csv
printf 'city,country\nK\xf8benhavn,Denmark\nZ\xfcrich,Switzerland\n' > nordic.csv
```

```sql
SELECT * FROM read_csv('japanese.csv', encoding := 'shift_jis');
```

```text
┌─────────┬─────────┐
│  word   │ meaning │
│ varchar │ varchar │
├─────────┼─────────┤
│ 日本    │ Japan   │
└─────────┴─────────┘
```

```sql
SELECT * FROM read_csv('nordic.csv', encoding := 'windows-1252');
```

```text
┌───────────┬─────────────┐
│   city    │   country   │
│  varchar  │   varchar   │
├───────────┼─────────────┤
│ København │ Denmark     │
│ Zürich    │ Switzerland │
└───────────┴─────────────┘
```

Without the right encoding, `read_csv` stops at the first byte that is not valid UTF-8 and suggests setting
it. `pintaildb_encodings()` lists every name `encoding` accepts, more than a thousand counting aliases such as `shift_jis`,
`shift-jis` and `shiftjis` for the same table:

```sql
SELECT count(*) AS encodings FROM pintaildb_encodings();
```

```text
┌───────────┐
│ encodings │
│   int64   │
├───────────┤
│      1351 │
└───────────┘
```
