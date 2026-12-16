# Text and binary

This page covers the types for text (`VARCHAR`), raw bytes (`BLOB`) and strings of bits (`BIT`): how to write
their values, how they compare, and collations. The functions on them are in the
[text](../../functions/text.md), [blob](../../functions/blob.md) and [bit](../../functions/bit.md)
function references.

## VARCHAR

`VARCHAR` (aliases `TEXT`, `STRING`, `CHAR`, `BPCHAR`, `NVARCHAR`) holds UTF-8 text of any length.

A length, as in `VARCHAR(10)` or `CHAR(2)`, is accepted so that table definitions written for other systems
work, but it is not checked: the column takes strings of any length, and `CHAR` does not pad with spaces.

```sql
CREATE TABLE codes (code CHAR(2), label VARCHAR(5));
INSERT INTO codes VALUES ('ABC', 'a longer label');
SELECT * FROM codes;
```

```text
┌─────────┬────────────────┐
│  code   │     label      │
│ varchar │    varchar     │
├─────────┼────────────────┤
│ ABC     │ a longer label │
└─────────┴────────────────┘
```

`length` counts characters; `strlen` counts bytes:

```sql
SELECT length('héllo') AS chars, strlen('héllo') AS bytes;
```

```text
┌───────┬───────┐
│ chars │ bytes │
│ int64 │ int64 │
├───────┼───────┤
│     5 │     6 │
└───────┴───────┘
```

## String literals

A string literal is written in single quotes. Write a single quote inside it as two quotes:

```sql
SELECT 'it''s' AS s;
```

```text
┌─────────┐
│    s    │
│ varchar │
├─────────┤
│ it's    │
└─────────┘
```

Backslashes have no special meaning in a plain literal: `'a\nb'` is four characters.

### Escape strings

A literal with `E` before the opening quote reads backslash escapes: `\n` (new line), `\t` (tab), `\r`,
`\\` (a backslash) and `\xHH` (a character by its hex code).

```sql
SELECT length('a\tb') AS plain, length(E'a\tb') AS escaped, E'\x41BC' AS hex;
```

```text
┌───────┬─────────┬─────────┐
│ plain │ escaped │   hex   │
│ int64 │  int64  │ varchar │
├───────┼─────────┼─────────┤
│     4 │       3 │ ABC     │
└───────┴─────────┴─────────┘
```

### Dollar-quoted strings

Text between `$$` and `$$`, or between two equal tags such as `$tag$`, is taken as it is: quotes and
backslashes inside need no escaping.

```sql
SELECT $$it's "quoted"$$ AS a, $sql$SELECT 'x'$sql$ AS b;
```

```text
┌───────────────┬────────────┐
│       a       │     b      │
│    varchar    │  varchar   │
├───────────────┼────────────┤
│ it's "quoted" │ SELECT 'x' │
└───────────────┴────────────┘
```

### Literals on several lines

Two string literals separated only by white space that includes a line break are joined into one:

```sql
SELECT 'Hello, '
       'world' AS s;
```

```text
┌──────────────┐
│      s       │
│   varchar    │
├──────────────┤
│ Hello, world │
└──────────────┘
```

To join strings in general, use `||` or `concat` from the [text function reference](../../functions/text.md).

## Comparing and sorting text

By default, text compares by its bytes, which for UTF-8 is the order of the Unicode code points. Upper-case
letters sort before lower-case ones, and the comparison is case and accent sensitive:

```sql
SELECT 'B' < 'a' AS upper_first, 'a' = 'A' AS same_case,
       'abc' < 'abd' AS ordered;
```

```text
┌─────────────┬───────────┬─────────┐
│ upper_first │ same_case │ ordered │
│   boolean   │  boolean  │ boolean │
├─────────────┼───────────┼─────────┤
│ true        │ false     │ true    │
└─────────────┴───────────┴─────────┘
```

### Collations

A collation changes how text compares, sorts and groups. These collations are available:

| Collation | Effect |
|---|---|
| `NOCASE` | ignores upper and lower case |
| `NOACCENT` | ignores accents (`é` equals `e`) |
| `NFC` | compares the Unicode NFC normal form, so differently composed equal characters match |

Combine them with a dot: `NOCASE.NOACCENT`. `PRAGMA collations` lists them.

Apply a collation to one expression with `COLLATE`:

```sql
SELECT 'Hello' COLLATE NOCASE = 'hello' AS nocase,
       'café' COLLATE NOACCENT = 'cafe' AS noaccent;
```

```text
┌─────────┬──────────┐
│ nocase  │ noaccent │
│ boolean │ boolean  │
├─────────┼──────────┤
│ true    │ true     │
└─────────┴──────────┘
```

Or give it to a column when you create the table; it then applies to every comparison, sort and grouping on
that column:

```sql
CREATE TABLE fruit (name VARCHAR COLLATE NOCASE);
INSERT INTO fruit VALUES ('Apple'), ('apple'), ('banana');
SELECT name FROM fruit WHERE name = 'APPLE';
```

```text
┌───────────────────┐
│       name        │
│ varchar('NOCASE') │
├───────────────────┤
│ Apple             │
│ apple             │
└───────────────────┘
```

The setting `default_collation` applies a collation to all text comparisons in the session:

```sql
SET default_collation = 'nocase';
SELECT 'A' = 'a' AS same;
RESET default_collation;
```

```text
┌─────────┐
│  same   │
│ boolean │
├─────────┤
│ true    │
└─────────┘
```

## BLOB

`BLOB` (aliases `BYTEA`, `BINARY`, `VARBINARY`) holds raw bytes. Write a blob as a string cast to `BLOB`,
with `\xHH` for each byte that is not printable ASCII, or as a hex literal `X'...'`:

```sql
SELECT '\xAA\x01abc'::BLOB AS b, octet_length(b) AS bytes, X'414243' AS hex;
```

```text
┌─────────────┬───────┬──────┐
│      b      │ bytes │ hex  │
│    blob     │ int64 │ blob │
├─────────────┼───────┼──────┤
│ \xAA\x01abc │     5 │ ABC  │
└─────────────┴───────┴──────┘
```

Blobs are shown the same way: printable ASCII bytes as characters, the others as `\xHH`. A cast from
`VARCHAR` to `BLOB` accepts only ASCII characters and `\x` escapes; to turn text into its UTF-8 bytes and
back, use `encode` and `decode`:

```sql
SELECT encode('é') AS bytes, decode('\xC3\xA9'::BLOB) AS text;
```

```text
┌──────────┬─────────┐
│  bytes   │  text   │
│   blob   │ varchar │
├──────────┼─────────┤
│ \xC3\xA9 │ é       │
└──────────┴─────────┘
```

```sql
SELECT 'é'::BLOB;
```

```text
Conversion Error: Invalid byte encountered in STRING -> BLOB conversion of string "é". All non-ascii characters must be escaped with hex codes (e.g. \xAA)

LINE 1: SELECT 'é'::BLOB;
                  ^^^^^^
```

`to_hex` and `from_hex` convert between a blob and a string of hex digits. Blobs compare byte by byte, and
`||` joins them.

```sql
SELECT to_hex('AB'::BLOB) AS hex, from_hex('4142') AS blob,
       'ab'::BLOB || 'cd'::BLOB AS joined;
```

```text
┌─────────┬──────┬────────┐
│   hex   │ blob │ joined │
│ varchar │ blob │  blob  │
├─────────┼──────┼────────┤
│ 4142    │ AB   │ abcd   │
└─────────┴──────┴────────┘
```

## BIT

`BIT` (alias `BITSTRING`) holds a string of bits, any number of them. Write it as a string of `0` and `1` cast
to `BIT`. The bitwise operators `&`, `|` and `~`, and the function `xor`, work on bit strings of the same length.

```sql
SELECT '101010'::BIT AS b, bit_count(b) AS ones, b & '110000'::BIT AS masked,
       ~b AS inverted;
```

```text
┌────────┬───────┬────────┬──────────┐
│   b    │ ones  │ masked │ inverted │
│  bit   │ int64 │  bit   │   bit    │
├────────┼───────┼────────┼──────────┤
│ 101010 │     3 │ 100000 │ 010101   │
└────────┴───────┴────────┴──────────┘
```

An integer casts to a bit string as wide as its type, and a bit string casts back:

```sql
SELECT 5::TINYINT::BIT AS bits, '101'::BIT::INTEGER AS n;
```

```text
┌──────────┬───────┐
│   bits   │   n   │
│   bit    │ int32 │
├──────────┼───────┤
│ 00000101 │     5 │
└──────────┴───────┘
```

`bitstring('1011', 8)` pads a bit string on the left to a given length. The other functions are in the
[bit function reference](../../functions/bit.md).
