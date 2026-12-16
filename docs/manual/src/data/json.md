# JSON files

PintailDB reads JSON files as tables and writes query results as JSON. This page covers reading newline-delimited and
array files, how column types are detected, nested values, reading whole objects as JSON, and writing. For functions
that work on JSON values see [JSON functions](../functions/json.md), and for the JSON type see
[Other types](../sql/types/other.md).

## Read a JSON file

A file can hold one JSON object per line (newline-delimited JSON, often named `.jsonl` or `.ndjson`):

```bash,run
cat > items.json <<'EOF'
{"id": 1, "name": "pen", "tags": ["office"], "size": {"w": 1, "h": 14}, "added": "2024-01-05"}
{"id": 2, "name": "bag", "tags": [], "size": {"w": 30, "h": 40}, "added": "2024-02-10"}
EOF
```

Put the file name in the `FROM` clause. A name that ends in `.json`, `.jsonl` or `.ndjson` (also with `.gz` or `.zst`
after it) is read as JSON. Each key of the objects becomes a column:

```sql
SELECT * FROM 'items.json';
```

```text
┌───────┬─────────┬───────────┬────────────────────────────┬────────────┐
│  id   │  name   │   tags    │            size            │   added    │
│ int64 │ varchar │ varchar[] │ struct(w bigint, h bigint) │    date    │
├───────┼─────────┼───────────┼────────────────────────────┼────────────┤
│     1 │ pen     │ [office]  │ {'w': 1, 'h': 14}          │ 2024-01-05 │
│     2 │ bag     │ []        │ {'w': 30, 'h': 40}         │ 2024-02-10 │
└───────┴─────────┴───────────┴────────────────────────────┴────────────┘
```

Or a file can hold one JSON array of objects:

```bash,run
cat > readings.json <<'EOF'
[
  {"id": 1, "value": 1.5},
  {"id": 2, "value": null}
]
EOF
```

```sql
SELECT * FROM 'readings.json';
```

```text
┌───────┬────────┐
│  id   │ value  │
│ int64 │ double │
├───────┼────────┤
│     1 │    1.5 │
│     2 │   NULL │
└───────┴────────┘
```

## read_json

The `read_json` table function reads a file with [options](#options). `read_json_auto` is another name for it, and
`read_ndjson` is `read_json` with `format = 'newline_delimited'`.

```sql
SELECT id, name FROM read_json('items.json', format = 'newline_delimited');
```

```text
┌───────┬─────────┐
│  id   │  name   │
│ int64 │ varchar │
├───────┼─────────┤
│     1 │ pen     │
│     2 │ bag     │
└───────┴─────────┘
```

`format` is one of:

| Format | The file holds |
|---|---|
| `'auto'` (default) | either of the others, found from the file |
| `'newline_delimited'` | one JSON value per line |
| `'array'` | one JSON array; each element is a row |
| `'unstructured'` | JSON values one after another, which may span lines |

A file in the wrong format is an error:

```sql
SELECT * FROM read_json('items.json', format = 'array');
```

```text
Invalid Input Error: Expected top-level JSON array with format='array', but first character is '{' in file "items.json".
 Try setting format='auto' or format='newline_delimited'.
```

```bash,run
printf '{"a": 1} {"a": 2}\n{"a":\n 3}\n' > loose.json
```

```sql
SELECT * FROM read_json('loose.json', format = 'unstructured');
```

```text
┌───────┐
│   a   │
│ int64 │
├───────┤
│     1 │
│     2 │
│     3 │
└───────┘
```

### Several files

A glob pattern or a list of names reads several files as one table, as for CSV (see
[Read several files](csv.md#read-several-files)). `filename = true` adds the file name as a column, and
`union_by_name = true` matches the columns of the files by name, with NULL where a file lacks one:

```bash,run
printf '{"a": 1}\n{"a": 2, "b": "x"}\n' > part1.json
printf '{"c": true}\n' > part2.json
```

```sql
SELECT *
FROM read_json(
    ['part1.json', 'part2.json'], union_by_name = true, filename = true
);
```

```text
┌───────┬─────────┬─────────┬────────────┐
│   a   │    b    │    c    │  filename  │
│ int64 │ varchar │ boolean │  varchar   │
├───────┼─────────┼─────────┼────────────┤
│     1 │ NULL    │ NULL    │ part1.json │
│     2 │ x       │ NULL    │ part1.json │
│  NULL │ NULL    │ true    │ part2.json │
└───────┴─────────┴─────────┴────────────┘
```

## Type detection

`read_json` reads a sample of the rows (20480 by default, set with `sample_size`; `-1` reads them all) and picks a type
for each key:

- numbers become BIGINT, or DOUBLE if any has a fraction;
- `true` and `false` become BOOLEAN;
- strings become VARCHAR, or DATE or TIMESTAMP when they all have that format;
- arrays become lists, and objects become structs (see [Nested values](#nested-values));
- a key whose values have types that do not fit together becomes [JSON](../sql/types/other.md).

```bash,run
cat > mixed.json <<'EOF'
{"a": 1, "b": "2024-01-05 10:00:00", "c": 1, "d": true, "e": "x"}
{"a": 2.5, "b": "2024-01-06 11:30:00", "c": "two", "d": false, "e": null}
EOF
```

```sql
SELECT * FROM 'mixed.json';
```

```text
┌────────┬─────────────────────┬───────┬─────────┬─────────┐
│   a    │          b          │   c   │    d    │    e    │
│ double │      timestamp      │ json  │ boolean │ varchar │
├────────┼─────────────────────┼───────┼─────────┼─────────┤
│    1.0 │ 2024-01-05 10:00:00 │ 1     │ true    │ x       │
│    2.5 │ 2024-01-06 11:30:00 │ "two" │ false   │ NULL    │
└────────┴─────────────────────┴───────┴─────────┴─────────┘
```

`dateformat` and `timestampformat` give the format of dates and timestamps in strings, with the `strptime` format
codes of [Date and time functions](../functions/date.md).

### Set the columns yourself

`columns` gives the keys to read and their types; other keys are left out:

```sql
SELECT *
FROM read_json(
    'items.json', columns = {id: 'INTEGER', name: 'VARCHAR', added: 'DATE'}
);
```

```text
┌───────┬─────────┬────────────┐
│  id   │  name   │   added    │
│ int32 │ varchar │    date    │
├───────┼─────────┼────────────┤
│     1 │ pen     │ 2024-01-05 │
│     2 │ bag     │ 2024-02-10 │
└───────┴─────────┴────────────┘
```

`maximum_depth` stops detection at a depth: below it, values are read as JSON. With `maximum_depth = 1`, every column
is JSON:

```sql
SELECT * FROM read_json('items.json', maximum_depth = 1);
```

```text
┌──────┬───────┬────────────┬─────────────────┬──────────────┐
│  id  │ name  │    tags    │      size       │    added     │
│ json │ json  │    json    │      json       │     json     │
├──────┼───────┼────────────┼─────────────────┼──────────────┤
│ 1    │ "pen" │ ["office"] │ {"w":1,"h":14}  │ "2024-01-05" │
│ 2    │ "bag" │ []         │ {"w":30,"h":40} │ "2024-02-10" │
└──────┴───────┴────────────┴─────────────────┴──────────────┘
```

## Nested values

Arrays are read as lists and objects as structs, so you can use the [list](../functions/list.md) and
[struct](../functions/struct.md) functions on them, and `unnest` to turn a list into rows:

```sql
SELECT name, size.w AS width, unnest(tags) AS tag FROM 'items.json';
```

```text
┌─────────┬───────┬─────────┐
│  name   │ width │   tag   │
│ varchar │ int64 │ varchar │
├─────────┼───────┼─────────┤
│ pen     │     1 │ office  │
└─────────┴───────┴─────────┘
```

When objects in the same place have different keys, the struct gets all of them, with NULL where a key is missing:

```bash,run
printf '{"id": 1, "scores": {"math": 90, "art": 75}}\n{"id": 2, "scores": {"bio": 60}}\n' > scores.json
```

```sql
SELECT * FROM 'scores.json';
```

```text
┌───────┬─────────────────────────────────────────────┐
│  id   │                   scores                    │
│ int64 │ struct(math bigint, art bigint, bio bigint) │
├───────┼─────────────────────────────────────────────┤
│     1 │ {'math': 90, 'art': 75, 'bio': NULL}        │
│     2 │ {'math': NULL, 'art': NULL, 'bio': 60}      │
└───────┴─────────────────────────────────────────────┘
```

Objects whose keys are data rather than a fixed set of names read better as a MAP. Detection makes a MAP when an
object has more keys than `map_inference_threshold` (200 by default) or when its keys appear in less than
`field_appearance_threshold` of the objects (0.1 by default). You can also ask for one in `columns`:

```sql
SELECT * FROM read_json('scores.json', map_inference_threshold = 0);
```

```text
┌───────┬──────────────────────┐
│  id   │        scores        │
│ int64 │ map(varchar, bigint) │
├───────┼──────────────────────┤
│     1 │ {math=90, art=75}    │
│     2 │ {bio=60}             │
└───────┴──────────────────────┘
```

```sql
SELECT *
FROM read_json(
    'scores.json', columns = {id: 'INTEGER', scores: 'MAP(VARCHAR, INTEGER)'}
);
```

```text
┌───────┬───────────────────────┐
│  id   │        scores         │
│ int32 │ map(varchar, integer) │
├───────┼───────────────────────┤
│     1 │ {math=90, art=75}     │
│     2 │ {bio=60}              │
└───────┴───────────────────────┘
```

## Records

By default (`records = 'auto'`) each object is a row and its keys are the columns. With `records = false` each value is
one column named `json`; that is how a file of plain values (not objects) is read too:

```sql
SELECT * FROM read_json('items.json', records = false);
```

```text
┌────────────────────────────────────────────────────────────────────────────────────────────────┐
│                                              json                                              │
│ struct(id bigint, "name" varchar, tags varchar[], size struct(w bigint, h bigint), added date) │
├────────────────────────────────────────────────────────────────────────────────────────────────┤
│ {'id': 1, 'name': pen, 'tags': [office], 'size': {'w': 1, 'h': 14}, 'added': 2024-01-05}       │
│ {'id': 2, 'name': bag, 'tags': [], 'size': {'w': 30, 'h': 40}, 'added': 2024-02-10}            │
└────────────────────────────────────────────────────────────────────────────────────────────────┘
```

```bash,run
printf '[1, 2, 3]\n' > numbers.json
```

```sql
SELECT * FROM 'numbers.json';
```

```text
┌───────┐
│ json  │
│ int64 │
├───────┤
│     1 │
│     2 │
│     3 │
└───────┘
```

## Read objects as raw JSON

`read_json_objects` returns each value of the file as it is, in one column `json` of type JSON, without detecting
anything. `read_ndjson_objects` is the same with `format = 'newline_delimited'`. Use the
[JSON functions](../functions/json.md) to take it apart:

```sql
SELECT json, json ->> 'name' AS name FROM read_json_objects('items.json');
```

```text
┌────────────────────────────────────────────────────────────────────────────────────────────────┬─────────┐
│                                              json                                              │  name   │
│                                              json                                              │ varchar │
├────────────────────────────────────────────────────────────────────────────────────────────────┼─────────┤
│ {"id": 1, "name": "pen", "tags": ["office"], "size": {"w": 1, "h": 14}, "added": "2024-01-05"} │ pen     │
│ {"id": 2, "name": "bag", "tags": [], "size": {"w": 30, "h": 40}, "added": "2024-02-10"}        │ bag     │
└────────────────────────────────────────────────────────────────────────────────────────────────┴─────────┘
```

It takes `format`, `compression`, `filename`, `ignore_errors` and the options for several files.

## Malformed JSON

A file that is not valid JSON is an error. `ignore_errors = true` reads the rows it can, with NULL for the values of a
row that does not parse:

```bash,run
printf '{"a": 1}\n{"a": oops}\n{"a": 3}\n' > broken.json
```

```sql
SELECT * FROM 'broken.json';
```

```text
Invalid Input Error: Malformed JSON in file "broken.json", at byte 7 in line 3: unexpected character.
```

```sql
SELECT * FROM read_json('broken.json', ignore_errors = true);
```

```text
┌───────┐
│   a   │
│ int64 │
├───────┤
│     1 │
│  NULL │
│     3 │
└───────┘
```

## Options

| Option | Type | Default | Meaning |
|---|---|---|---|
| `format` | VARCHAR | `'auto'` | `'auto'`, `'newline_delimited'`, `'array'` or `'unstructured'` |
| `records` | VARCHAR or BOOLEAN | `'auto'` | whether objects are rows with a column per key (`true`), or one `json` column (`false`) |
| `columns` | STRUCT | detected | the keys to read and their types: `{id: 'INTEGER'}` |
| `auto_detect` | BOOLEAN | true | detect the columns and their types |
| `sample_size` | BIGINT | 20480 | rows read to detect the types; `-1` reads them all |
| `maximum_depth` | BIGINT | -1 (no limit) | how deep detection goes; below it, values are JSON |
| `map_inference_threshold` | BIGINT | 200 | objects with more keys than this become a MAP; `-1` never makes a MAP |
| `field_appearance_threshold` | DOUBLE | 0.1 | objects whose keys appear in fewer objects than this share become a MAP |
| `dateformat` | VARCHAR | detected | the format of dates in strings |
| `timestampformat` | VARCHAR | detected | the format of timestamps in strings |
| `ignore_errors` | BOOLEAN | false | read malformed rows as NULL instead of failing |
| `compression` | VARCHAR | from the file name | `'gzip'`, `'zstd'` or `'none'` |
| `filename` | BOOLEAN | false | add a `filename` column |
| `union_by_name` | BOOLEAN | false | match the columns of several files by name |
| `hive_partitioning` | BOOLEAN | detected | read `key=value` folder names as columns |
| `maximum_sample_files` | BIGINT | 32 | files read to detect the types; `-1` reads them all |
| `allow_empty` | BOOLEAN | false | a pattern that matches no file reads no rows |

## Load into a table

Load a JSON file with `CREATE TABLE ... AS`, `INSERT INTO ... SELECT`, or `COPY ... FROM` with `FORMAT json`. `COPY`
reads the file with the table's column types:

```sql
CREATE TABLE items AS SELECT * FROM 'items.json';
CREATE TABLE prices (id INTEGER, value DOUBLE);
COPY prices FROM 'readings.json' (FORMAT json);
INSERT INTO prices SELECT * FROM read_json('readings.json');
SELECT count(*) FROM prices;
```

```text
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│            4 │
└──────────────┘
```

## Write a JSON file

`COPY ... TO` with `FORMAT json` (or a name that ends in `.json`) writes one object per line. Lists and structs are
written as JSON arrays and objects, and NULL as `null`. The examples write to `/dev/stdout`, which prints the file in
the shell:

```sql
COPY items TO '/dev/stdout' (FORMAT json);
```

```text
{"id":1,"name":"pen","tags":["office"],"size":{"w":1,"h":14},"added":"2024-01-05"}
{"id":2,"name":"bag","tags":[],"size":{"w":30,"h":40},"added":"2024-02-10"}
```

`ARRAY true` writes one JSON array instead:

```sql
COPY (SELECT id, name FROM items) TO '/dev/stdout' (FORMAT json, ARRAY true);
```

```text
[
	{"id":1,"name":"pen"},
	{"id":2,"name":"bag"}
]
```

`DATEFORMAT` and `TIMESTAMPFORMAT` set how dates and timestamps are written, and `COMPRESSION` (`gzip` or `zstd`)
compresses the file; a name that ends in `.gz` or `.zst` is compressed without it.

```sql
COPY (SELECT name, added FROM items)
TO '/dev/stdout' (FORMAT json, DATEFORMAT '%d/%m/%Y');
COPY items TO 'items.json.gz';
SELECT count(*) FROM 'items.json.gz';
```

```text
{"name":"pen","added":"05/01/2024"}
{"name":"bag","added":"10/02/2024"}
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│            2 │
└──────────────┘
```

See [COPY](copy.md) for the options all formats share.
