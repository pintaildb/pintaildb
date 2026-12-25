# Text functions

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers off -->

Functions on strings (VARCHAR): searching, slicing, formatting and comparing text. The result of each example is shown under it.

| Function | Description |
|---|---|
| [`array_length`](#array_length) | The number of elements in `list`, given as dimension `1`. |
| [`ascii`](#ascii) | The Unicode code point of the first character of `string`, as an `INTEGER`. |
| [`bar`](#bar) | Draws a horizontal bar of block characters for `x` on a scale from `min` to `max`. |
| [`bin`](#bin) | Writes out the bytes of `string` as a string of `0` and `1` digits, eight per byte. |
| [`bit_length`](#bit_length) | The size of `string` in bits: its UTF-8 byte count times 8. |
| [`chr`](#chr) | The one-character string for the Unicode code point `code_point`. |
| [`concat`](#concat) | Joins all arguments end to end into one string, or into one list when the arguments are lists. |
| [`concat_ws`](#concat_ws) | Joins the `string` arguments into one string, putting `separator` between each pair. |
| [`contains`](#contains) | `true` when `search_string` occurs anywhere inside `string`, `false` otherwise. |
| [`damerau_levenshtein`](#damerau_levenshtein) | Counts the fewest edits that turn `s1` into `s2`, where an edit inserts, deletes or substitutes one character or swaps two neighbouring characters. |
| [`format`](#format) | Builds a string from the template `format`, replacing each `{}` placeholder with the next argument. |
| [`format_bytes`](#format_bytes) | Turns a byte count `integer` into readable text with binary units (KiB, MiB, GiB, ...; 1 KiB = 1024 bytes), keeping one decimal. |
| [`hamming`](#hamming) | The number of positions at which `s1` and `s2` hold different characters. |
| [`hex`](#hex) | Writes out the bytes of `string` as hexadecimal digits, two per byte, in upper case. |
| [`hive_partition_component`](#hive_partition_component) | Builds the `name=value` directory name used for one column of a hive-partitioned layout. |
| [`ilike_escape`](#ilike_escape) | A case-insensitive `ILIKE` test of `string` against the pattern `like_specifier`, where `escape_character` placed before `%` or `_` makes it match that character literally. |
| [`instr`](#instr) | The 1-based character position at which `search_string` first appears in `string`, or `0` if it does not appear. |
| [`jaccard`](#jaccard) | A similarity score from 0 to 1 for `s1` and `s2`: the number of distinct characters the two have in common divided by the number of distinct characters in either. |
| [`jaro_similarity`](#jaro_similarity) | A similarity score from 0 to 1 for `s1` and `s2` based on the Jaro measure (matching characters and transpositions). |
| [`jaro_winkler_similarity`](#jaro_winkler_similarity) | A similarity score from 0 to 1 for `s1` and `s2`: the Jaro score raised for strings that share a common prefix. |
| [`left`](#left) | The first `count` characters of `string`. |
| [`left_grapheme`](#left_grapheme) | The first `count` grapheme clusters (characters as a reader sees them) of `string`. |
| [`length`](#length) | The number of Unicode characters (code points) in `string`, as a `BIGINT`. |
| [`length_grapheme`](#length_grapheme) | Counts what a reader sees as separate characters (extended grapheme clusters) in `string`. |
| [`levenshtein`](#levenshtein) | Counts the fewest single-character insertions, deletions and substitutions that turn `s1` into `s2`. |
| [`like_escape`](#like_escape) | A case-sensitive `LIKE` test of `string` against the pattern `like_specifier`, where `escape_character` placed before `%` or `_` makes it match that character literally. |
| [`list_concat`](#list_concat) | Builds one list from the elements of every `list` argument, in order. |
| [`lower`](#lower) | Returns `string` with every letter changed to its lower-case form. |
| [`lpad`](#lpad) | Makes `string` exactly `count` characters long: adds copies of `character` in front when it is shorter, and keeps only the first `count` characters when it is longer. |
| [`ltrim`](#ltrim) | Strips from the start of `string` every leading character that appears in `characters`. |
| [`md5`](#md5) | Computes the MD5 digest of `string` and gives it as 32 lower-case hexadecimal characters (`VARCHAR`). |
| [`md5_number`](#md5_number) | Computes the MD5 digest of `string` and gives it as a 128-bit number (`UHUGEINT`). |
| [`md5_number_lower`](#md5_number_lower) | Returns the last 8 bytes of the MD5 hash of `param`, read as a little-endian `UBIGINT`; this is the high 64 bits of `md5_number(param)`. |
| [`md5_number_upper`](#md5_number_upper) | Returns the first 8 bytes of the MD5 hash of `param`, read as a little-endian `UBIGINT`; this is the low 64 bits of `md5_number(param)`. |
| [`nfc_normalize`](#nfc_normalize) | Puts `string` into Unicode Normalization Form C, so that a letter written as base letter plus combining mark becomes the single precomposed character. |
| [`not_ilike_escape`](#not_ilike_escape) | The negation of `ilike_escape`: `true` when `string` does not match the pattern `like_specifier`, ignoring case. |
| [`not_like_escape`](#not_like_escape) | The negation of `like_escape`: `true` when `string` does not match the case-sensitive pattern `like_specifier`. |
| [`octet_length`](#octet_length) | How many bytes are needed to hold the bits of `bitstring`: its bit count divided by 8, rounded up. |
| [`overlay`](#overlay) | Writes `replacement` into `string` at character position `start` (1-based), taking out `count` characters there. |
| [`parse_dirname`](#parse_dirname) | The first directory in `path`, using the separator style chosen by `separator`: `'system'`, `'both_slash'` (the default), `'forward_slash'` or `'backslash'`. |
| [`parse_dirpath`](#parse_dirpath) | Everything in `path` before its last separator, i.e. |
| [`parse_filename`](#parse_filename) | The final component of the path `string`, such as the file name. |
| [`parse_formatted_bytes`](#parse_formatted_bytes) | Reads a size such as `'1.5 MiB'` or `'2 MB'` and returns the number of bytes. |
| [`parse_path`](#parse_path) | Splits `path` into a list of its parts, directories first and the file name last; a leading root separator becomes its own element. |
| [`path_join`](#path_join) | Builds one path from `path` and the following parts, adding separators between them and removing `.` and `..` segments and repeated separators. |
| [`prefix`](#prefix) | Tests whether `string` begins with `search_string`. |
| [`printf`](#printf) | Builds a string from the template `format` in the style of C's `printf`: each `%` specifier such as `%s`, `%d` or `%.2f` is replaced by the next argument. |
| [`regexp_escape`](#regexp_escape) | Puts a backslash before every ASCII character of `string` other than letters, digits and `_`, so the result can be used as a regular expression that matches `string` literally. |
| [`regexp_extract`](#regexp_extract) | Returns the first part of `string` matched by `regex`, or an empty string when nothing matches. |
| [`regexp_extract_all`](#regexp_extract_all) | Collects every non-overlapping match of `regex` in `string` into a list. |
| [`regexp_full_match`](#regexp_full_match) | Tests whether `regex` matches the whole of `string`, not just part of it. |
| [`regexp_matches`](#regexp_matches) | Tests whether `regex` matches somewhere in `string`. |
| [`regexp_replace`](#regexp_replace) | Substitutes `replacement` for the first match of `regex` in `string`; pass `'g'` in `options` to substitute every match. |
| [`regexp_split_to_table`](#regexp_split_to_table) | Splits `text` at each match of the regular expression `pattern` and returns one row per part. |
| [`repeat`](#repeat) | Returns `string` written `count` times in a row. |
| [`replace`](#replace) | Returns `string` with every occurrence of `source` changed to `target`. |
| [`reverse`](#reverse) | Returns the characters of `string` in the opposite order. |
| [`right`](#right) | The last `count` characters of `string`. |
| [`right_grapheme`](#right_grapheme) | The last `count` grapheme clusters (characters as a reader sees them) of `string`. |
| [`rpad`](#rpad) | Makes `string` exactly `count` characters long: adds copies of `character` at the end when it is shorter, and keeps only the first `count` characters when it is longer. |
| [`rtrim`](#rtrim) | Strips from the end of `string` every trailing character that appears in `characters`. |
| [`sha1`](#sha1) | Computes the SHA-1 digest of `value` and gives it as 40 lower-case hexadecimal characters. |
| [`sha256`](#sha256) | Computes the SHA-256 digest of `value` and gives it as 64 lower-case hexadecimal characters. |
| [`split_part`](#split_part) | Splits `string` at `delimiter` and returns the part at `position` (1-based; a negative `position` counts from the end). |
| [`starts_with`](#starts_with) | Operator form of `starts_with`: `true` when `string` begins with `search_string`. |
| [`string_split`](#string_split) | Cuts `string` at every occurrence of `separator` and returns the pieces as a list of `VARCHAR`. |
| [`string_split_regex`](#string_split_regex) | Cuts `string` wherever the regular expression `regex` matches and returns the pieces as a list. |
| [`strip_accents`](#strip_accents) | Removes diacritical marks from the letters in `string`, leaving the base letters, e.g. |
| [`strlen`](#strlen) | The size of `string` in bytes of UTF-8. |
| [`substring`](#substring) | Takes the part of `string` that begins at character position `start` (the first character is position 1). |
| [`substring_grapheme`](#substring_grapheme) | Like `substring`, but positions and `length` count grapheme clusters (characters as a reader sees them) rather than code points. |
| [`suffix`](#suffix) | Tests whether the last characters of `string` are exactly `search_string`. |
| [`to_base`](#to_base) | Writes the non-negative integer `number` in base `radix` (2 to 36), with upper-case letters for digits above 9. |
| [`translate`](#translate) | Maps characters one by one: each character of `string` found at some position in `from` becomes the character at the same position in `to`. |
| [`trim`](#trim) | Strips characters that appear in `characters` from both ends of `string`. |
| [`unbin`](#unbin) | Reads `value` as a string of binary digits and returns the bytes it spells as a `BLOB`. |
| [`unhex`](#unhex) | Reads `value` as hexadecimal digits, two per byte, and returns those bytes as a `BLOB`. |
| [`unicode`](#unicode) | The Unicode code point of the first character of `string`, as an `INTEGER`. |
| [`upper`](#upper) | Returns `string` with every letter changed to its upper-case form. |
| [`url_decode`](#url_decode) | Reverses percent-encoding: each `%XX` sequence in `string` becomes the byte it names, and `+` becomes a space. |
| [`url_encode`](#url_encode) | Percent-encodes `string` for use in a URL: every byte outside letters, digits and `-`, `_`, `.`, `~` becomes `%` followed by two hex digits. |

## array_length

```text
array_length(list ANY[], dimension BIGINT) → BIGINT
array_length(list ANY[]) → BIGINT
```

- `array_length(list ANY[], dimension BIGINT) → BIGINT`: The number of elements in `list`, given as dimension `1`. Only dimension `1` is supported; any other `dimension` raises a not-implemented error.
- `array_length(list ANY[]) → BIGINT`: The number of elements in `list`.

```sql
SELECT array_length([[1, 2], [3, 4, 5]], 1);
```

```text
2
```

```sql
SELECT array_length(['a', 'b', 'c', 'd']);
```

```text
4
```

## ascii

```text
ascii(string VARCHAR) → INTEGER
```

The Unicode code point of the first character of `string`, as an `INTEGER`. An empty string gives `0`.

```sql
SELECT ascii('€uro');
```

```text
8364
```

## bar

```text
bar(x DOUBLE, min DOUBLE, max DOUBLE) → VARCHAR
bar(x DOUBLE, min DOUBLE, max DOUBLE, width DOUBLE) → VARCHAR
```

Draws a horizontal bar of block characters for `x` on a scale from `min` to `max`. The text is always `width` characters wide (80 if omitted), filled in proportion to where `x` lies; values outside the range are clamped.

```sql
SELECT bar(30, 0, 100, 20);
```

```text
██████
```

## bin

```text
bin(string VARCHAR) → VARCHAR
bin(value BLOB) → VARCHAR
bin(value BIGINT) → VARCHAR
bin(value UBIGINT) → VARCHAR
bin(value HUGEINT) → VARCHAR
bin(value UHUGEINT) → VARCHAR
bin(value BIGNUM) → VARCHAR
```

- `bin(string VARCHAR) → VARCHAR`: Writes out the bytes of `string` as a string of `0` and `1` digits, eight per byte.
- `bin(value BLOB) → VARCHAR`: Writes the integer `value` in base 2, without leading zeros. Negative numbers appear as their 64-bit two's complement.
- `bin(value BIGINT) → VARCHAR`: Writes the integer `value` in base 2, without leading zeros. Negative numbers appear as their 64-bit two's complement.
- `bin(value UBIGINT) → VARCHAR`: Writes the integer `value` in base 2, without leading zeros. Negative numbers appear as their 64-bit two's complement.
- `bin(value HUGEINT) → VARCHAR`: Writes the integer `value` in base 2, without leading zeros. Negative numbers appear as their 64-bit two's complement.
- `bin(value UHUGEINT) → VARCHAR`: Writes the integer `value` in base 2, without leading zeros. Negative numbers appear as their 64-bit two's complement.
- `bin(value BIGNUM) → VARCHAR`: Writes the integer `value` in base 2, without leading zeros. Negative numbers appear as their 64-bit two's complement.

Also: `to_binary`.

```sql
SELECT bin('Hi');
```

```text
0100100001101001
```

```sql
SELECT bin(10);
```

```text
1010
```

## bit_length

```text
bit_length(string VARCHAR) → BIGINT
bit_length(bit BIT) → BIGINT
```

- `bit_length(string VARCHAR) → BIGINT`: The size of `string` in bits: its UTF-8 byte count times 8.
- `bit_length(bit BIT) → BIGINT`: The number of bits in the bitstring `bit`; the same as `length` for a `BIT` value.

```sql
SELECT bit_length('hi!');
```

```text
24
```

```sql
SELECT bit_length('10110'::BIT);
```

```text
5
```

## chr

```text
chr(code_point INTEGER) → VARCHAR
```

The one-character string for the Unicode code point `code_point`. Values above the highest valid code point are an error.

```sql
SELECT chr(8364);
```

```text
€
```

## concat

```text
concat(value ANY) → ANY
```

Joins all arguments end to end into one string, or into one list when the arguments are lists. `NULL` arguments are ignored rather than making the result `NULL`; the `||` operator behaves differently there.

```sql
SELECT concat('Hello', ' ', 'World');
```

```text
Hello World
```

```sql
SELECT concat([1, 2, 3], NULL, [4, 5, 6]);
```

```text
[1, 2, 3, 4, 5, 6]
```

## concat_ws

```text
concat_ws(separator VARCHAR, string ANY) → VARCHAR
```

Joins the `string` arguments into one string, putting `separator` between each pair. `NULL` arguments are left out; a `NULL` `separator` gives `NULL`.

```sql
SELECT concat_ws(' / ', 'north', NULL, 'south', 'east');
```

```text
north / south / east
```

## contains

```text
contains(map MAP(K, V), key K) → BOOLEAN
contains(string VARCHAR, search_string VARCHAR) → BOOLEAN
contains(list T[], element T) → BOOLEAN
contains(struct TUPLE, entry ANY) → BOOLEAN
```

`true` when `search_string` occurs anywhere inside `string`, `false` otherwise. An empty `search_string` always matches.

```sql
SELECT contains('sunflower', 'flow');
```

```text
true
```

## damerau_levenshtein

```text
damerau_levenshtein(s1 VARCHAR, s2 VARCHAR) → BIGINT
```

Counts the fewest edits that turn `s1` into `s2`, where an edit inserts, deletes or substitutes one character or swaps two neighbouring characters. Comparison is case-sensitive.

```sql
SELECT damerau_levenshtein('receive', 'recieve');
```

```text
1
```

## format

```text
format(format VARCHAR) → VARCHAR
```

Builds a string from the template `format`, replacing each `{}` placeholder with the next argument. Placeholders can carry a position and format spec, e.g. `{1}` or `{:.2f}`.

```sql
SELECT format('{} has {} rows', 'orders', 1500);
```

```text
orders has 1500 rows
```

## format_bytes

```text
format_bytes(integer BIGINT) → VARCHAR
```

Turns a byte count `integer` into readable text with binary units (KiB, MiB, GiB, ...; 1 KiB = 1024 bytes), keeping one decimal. Counts under 1 KiB are shown as bytes.

```sql
SELECT format_bytes(1536);
```

```text
1.5 KiB
```

## hamming

```text
hamming(s1 VARCHAR, s2 VARCHAR) → BIGINT
```

The number of positions at which `s1` and `s2` hold different characters. Both strings must be the same length, otherwise it is an error; comparison is case-sensitive.

Also: `mismatches`.

```sql
SELECT hamming('karolin', 'kathrin');
```

```text
3
```

## hex

```text
hex(string VARCHAR) → VARCHAR
hex(blob BLOB) → VARCHAR
hex(value BIGINT) → VARCHAR
hex(value UBIGINT) → VARCHAR
hex(value HUGEINT) → VARCHAR
hex(value UHUGEINT) → VARCHAR
hex(value BIGNUM) → VARCHAR
```

- `hex(string VARCHAR) → VARCHAR`: Writes out the bytes of `string` as hexadecimal digits, two per byte, in upper case.
- `hex(blob BLOB) → VARCHAR`: Writes out the bytes of `blob` as a `VARCHAR` of upper-case hexadecimal digits, two per byte.
- `hex(value BIGINT) → VARCHAR`: Writes the integer `value` in base 16 with upper-case digits and no leading zeros. Negative numbers appear as their 64-bit two's complement.
- `hex(value UBIGINT) → VARCHAR`: Writes the integer `value` in base 16 with upper-case digits and no leading zeros. Negative numbers appear as their 64-bit two's complement.
- `hex(value HUGEINT) → VARCHAR`: Writes the integer `value` in base 16 with upper-case digits and no leading zeros. Negative numbers appear as their 64-bit two's complement.
- `hex(value UHUGEINT) → VARCHAR`: Writes the integer `value` in base 16 with upper-case digits and no leading zeros. Negative numbers appear as their 64-bit two's complement.
- `hex(value BIGNUM) → VARCHAR`: Writes the integer `value` in base 16 with upper-case digits and no leading zeros. Negative numbers appear as their 64-bit two's complement.

Also: `to_hex`.

```sql
SELECT hex('Hi');
```

```text
4869
```

```sql
SELECT hex('\x0A\xFF'::BLOB);
```

```text
0AFF
```

```sql
SELECT hex(255);
```

```text
FF
```

## hive_partition_component

```text
hive_partition_component(name VARCHAR, value ANY) → VARCHAR
```

Builds the `name=value` directory name used for one column of a hive-partitioned layout. Both sides are percent-encoded as `url_encode` does; a `NULL` `value` is written as `__HIVE_DEFAULT_PARTITION__`.

```sql
SELECT hive_partition_component('region', 'EU west');
```

```text
region=EU%20west
```

## ilike_escape

```text
ilike_escape(string VARCHAR, like_specifier VARCHAR, escape_character VARCHAR) → BOOLEAN
```

A case-insensitive `ILIKE` test of `string` against the pattern `like_specifier`, where `escape_character` placed before `%` or `_` makes it match that character literally.

```sql
SELECT ilike_escape('50% OFF', '50!% off', '!');
```

```text
true
```

## instr

```text
instr(string VARCHAR, search_string VARCHAR) → BIGINT
```

The 1-based character position at which `search_string` first appears in `string`, or `0` if it does not appear.

Also: `strpos`, `position`.

```sql
SELECT instr('test test', 'es');
```

```text
2
```

## jaccard

```text
jaccard(s1 VARCHAR, s2 VARCHAR) → DOUBLE
```

A similarity score from 0 to 1 for `s1` and `s2`: the number of distinct characters the two have in common divided by the number of distinct characters in either. Case-sensitive; character order does not matter.

```sql
SELECT jaccard('night', 'nacht');
```

```text
0.42857142857142855
```

## jaro_similarity

```text
jaro_similarity(s1 VARCHAR, s2 VARCHAR) → DOUBLE
jaro_similarity(s1 VARCHAR, s2 VARCHAR, score_cutoff DOUBLE) → DOUBLE
```

A similarity score from 0 to 1 for `s1` and `s2` based on the Jaro measure (matching characters and transpositions). Case-sensitive. A score below `score_cutoff` (default 0) is reported as `0`.

```sql
SELECT jaro_similarity('martha', 'marhta');
```

```text
0.9444444444444445
```

## jaro_winkler_similarity

```text
jaro_winkler_similarity(s1 VARCHAR, s2 VARCHAR) → DOUBLE
jaro_winkler_similarity(s1 VARCHAR, s2 VARCHAR, score_cutoff DOUBLE) → DOUBLE
```

A similarity score from 0 to 1 for `s1` and `s2`: the Jaro score raised for strings that share a common prefix. Case-sensitive. A score below `score_cutoff` (default 0) is reported as `0`.

```sql
SELECT jaro_winkler_similarity('martha', 'marhta');
```

```text
0.9611111111111111
```

## left

```text
left(string VARCHAR, count BIGINT) → VARCHAR
```

The first `count` characters of `string`. A negative `count` drops that many characters from the end instead.

```sql
SELECT left('PintailDB', 7);
```

```text
Pintail
```

## left_grapheme

```text
left_grapheme(string VARCHAR, count BIGINT) → VARCHAR
```

The first `count` grapheme clusters (characters as a reader sees them) of `string`.

```sql
SELECT left_grapheme('👨‍👩‍👧xyz', 2);
```

```text
👨‍👩‍👧x
```

## length

```text
length(string VARCHAR) → BIGINT
length(bit BIT) → BIGINT
length(list ANY[]) → BIGINT
```

- `length(string VARCHAR) → BIGINT`: The number of Unicode characters (code points) in `string`, as a `BIGINT`. Use `strlen` for the size in bytes.
- `length(bit BIT) → BIGINT`: The number of bits in the bitstring `bit`.
- `length(list ANY[]) → BIGINT`: The number of elements in `list`. Only the top level is counted; nested lists count as one element each.

Also: `len`, `char_length`, `character_length`.

```sql
SELECT length('naïve');
```

```text
5
```

```sql
SELECT length('10110'::BIT);
```

```text
5
```

```sql
SELECT length([[1, 2], [3], []]);
```

```text
3
```

## length_grapheme

```text
length_grapheme(string VARCHAR) → BIGINT
```

Counts what a reader sees as separate characters (extended grapheme clusters) in `string`. An emoji built from several code points, such as a family emoji, counts once.

```sql
SELECT length_grapheme('👨‍👩‍👧e');
```

```text
2
```

## levenshtein

```text
levenshtein(s1 VARCHAR, s2 VARCHAR) → BIGINT
```

Counts the fewest single-character insertions, deletions and substitutions that turn `s1` into `s2`. Comparison is case-sensitive.

Also: `editdist3`.

```sql
SELECT levenshtein('kitten', 'sitting');
```

```text
3
```

## like_escape

```text
like_escape(string VARCHAR, like_specifier VARCHAR, escape_character VARCHAR) → BOOLEAN
```

A case-sensitive `LIKE` test of `string` against the pattern `like_specifier`, where `escape_character` placed before `%` or `_` makes it match that character literally.

```sql
SELECT like_escape('100%', '100!%', '!');
```

```text
true
```

## list_concat

```text
list_concat() → ANY[]
```

Builds one list from the elements of every `list` argument, in order. `NULL` arguments are ignored. The `||` operator does the same for two lists.

Also: `list_cat`, `array_concat`, `array_cat`.

```sql
SELECT list_concat([10], NULL, [20, 30], []);
```

```text
[10, 20, 30]
```

## lower

```text
lower(string VARCHAR) → VARCHAR
```

Returns `string` with every letter changed to its lower-case form.

Also: `lcase`.

```sql
SELECT lower('PintailDB SQL');
```

```text
pintaildb sql
```

## lpad

```text
lpad(string VARCHAR, count INTEGER, character VARCHAR) → VARCHAR
```

Makes `string` exactly `count` characters long: adds copies of `character` in front when it is shorter, and keeps only the first `count` characters when it is longer.

```sql
SELECT lpad('42', 5, '0');
```

```text
00042
```

## ltrim

```text
ltrim(string VARCHAR) → VARCHAR
ltrim(string VARCHAR, characters VARCHAR) → VARCHAR
```

Strips from the start of `string` every leading character that appears in `characters`. Without `characters`, spaces are stripped.

```sql
SELECT ltrim('    test  ');
```

```text
test
```

```sql
SELECT ltrim('>>>>test<<', '><');
```

```text
test<<
```

## md5

```text
md5(string VARCHAR) → VARCHAR
md5(blob BLOB) → VARCHAR
```

- `md5(string VARCHAR) → VARCHAR`: Computes the MD5 digest of `string` and gives it as 32 lower-case hexadecimal characters (`VARCHAR`).
- `md5(blob BLOB) → VARCHAR`: Computes the MD5 digest of the bytes in `blob` and gives it as 32 lower-case hexadecimal characters (`VARCHAR`).

```sql
SELECT md5('pintail');
```

```text
9e540a85fe5efbcd2403edcb7a86e68b
```

```sql
SELECT md5('\x00\xFF'::BLOB);
```

```text
d07d34efac6328007ad67c7e0a985e00
```

## md5_number

```text
md5_number(string VARCHAR) → UHUGEINT
md5_number(blob BLOB) → UHUGEINT
```

- `md5_number(string VARCHAR) → UHUGEINT`: Computes the MD5 digest of `string` and gives it as a 128-bit number (`UHUGEINT`).
- `md5_number(blob BLOB) → UHUGEINT`: Computes the MD5 digest of the bytes in `blob` and gives it as a 128-bit number (`UHUGEINT`).

```sql
SELECT md5_number('pintail');
```

```text
185959647263401020011283703650914555038
```

```sql
SELECT md5_number('\x00\xFF'::BLOB);
```

```text
491159662389684869692854939675819472
```

## md5_number_lower

```text
md5_number_lower(param)
```

Returns the last 8 bytes of the MD5 hash of `param`, read as a little-endian `UBIGINT`; this is the high 64 bits of `md5_number(param)`.

```sql
SELECT md5_number_lower('abc');
```

```text,no-check
8250560606382298838
```

## md5_number_upper

```text
md5_number_upper(param)
```

Returns the first 8 bytes of the MD5 hash of `param`, read as a little-endian `UBIGINT`; this is the low 64 bits of `md5_number(param)`.

```sql
SELECT md5_number_upper('abc');
```

```text,no-check
12704604231530709392
```

## nfc_normalize

```text
nfc_normalize(string VARCHAR) → VARCHAR
```

Puts `string` into Unicode Normalization Form C, so that a letter written as base letter plus combining mark becomes the single precomposed character. Normalize text from mixed sources before comparing or sorting it.

```sql
SELECT length(nfc_normalize('e' || chr(769)));
```

```text
1
```

## not_ilike_escape

```text
not_ilike_escape(string VARCHAR, like_specifier VARCHAR, escape_character VARCHAR) → BOOLEAN
```

The negation of `ilike_escape`: `true` when `string` does not match the pattern `like_specifier`, ignoring case. `escape_character` marks a following `%` or `_` as literal.

```sql
SELECT not_ilike_escape('50% OFF', '50!% off', '!');
```

```text
false
```

## not_like_escape

```text
not_like_escape(string VARCHAR, like_specifier VARCHAR, escape_character VARCHAR) → BOOLEAN
```

The negation of `like_escape`: `true` when `string` does not match the case-sensitive pattern `like_specifier`. `escape_character` marks a following `%` or `_` as literal.

```sql
SELECT not_like_escape('100%', '100!%', '!');
```

```text
false
```

## octet_length

```text
octet_length(bitstring BIT) → BIGINT
octet_length(blob BLOB) → BIGINT
```

- `octet_length(bitstring BIT) → BIGINT`: How many bytes are needed to hold the bits of `bitstring`: its bit count divided by 8, rounded up.
- `octet_length(blob BLOB) → BIGINT`: The size of `blob` in bytes.

```sql
SELECT octet_length('1011001110'::BIT);
```

```text
2
```

```sql
SELECT octet_length('\x01\x02\x03'::BLOB);
```

```text
3
```

## overlay

```text
overlay(string VARCHAR, replacement VARCHAR, start BIGINT) → VARCHAR
overlay(string VARCHAR, replacement VARCHAR, start BIGINT, count BIGINT) → VARCHAR
```

Writes `replacement` into `string` at character position `start` (1-based), taking out `count` characters there. Without `count`, as many characters are taken out as `replacement` has.

```sql
SELECT overlay('hello' placing 'xyz' from 2 for 3);
```

```text
hxyzo
```

```sql
SELECT overlay('hello' placing 'xyz' from 2);
```

```text
hxyzo
```

## parse_dirname

```text
parse_dirname(path VARCHAR) → VARCHAR
parse_dirname(path VARCHAR, separator VARCHAR) → VARCHAR
```

The first directory in `path`, using the separator style chosen by `separator`: `'system'`, `'both_slash'` (the default), `'forward_slash'` or `'backslash'`. For an absolute path this is the root separator.

```sql
SELECT parse_dirname('logs/2024/app.log');
```

```text
logs
```

## parse_dirpath

```text
parse_dirpath(path VARCHAR) → VARCHAR
parse_dirpath(path VARCHAR, separator VARCHAR) → VARCHAR
```

Everything in `path` before its last separator, i.e. the directory that holds the final component. `separator` picks the style: `'system'`, `'both_slash'` (the default), `'forward_slash'` or `'backslash'`.

```sql
SELECT parse_dirpath('logs/2024/app.log');
```

```text
logs/2024
```

## parse_filename

```text
parse_filename(string VARCHAR) → VARCHAR
parse_filename(string VARCHAR, separator VARCHAR) → VARCHAR
parse_filename(string VARCHAR, trim_extension BOOLEAN) → VARCHAR
parse_filename(string VARCHAR, trim_extension BOOLEAN, separator VARCHAR) → VARCHAR
```

The final component of the path `string`, such as the file name. With `trim_extension` set to `true` the last extension is removed (default `false`). `separator` picks the style: `'system'`, `'both_slash'` (the default), `'forward_slash'` or `'backslash'`.

```sql
SELECT parse_filename('logs/2024/app.log', true);
```

```text
app
```

## parse_formatted_bytes

```text
parse_formatted_bytes(string VARCHAR) → UBIGINT
```

Reads a size such as `'1.5 MiB'` or `'2 MB'` and returns the number of bytes. KiB, MiB, ... are powers of 1024 and KB, MB, ... powers of 1000; a unit is required.

```sql
SELECT parse_formatted_bytes('1.5 MiB');
```

```text
1572864
```

## parse_path

```text
parse_path(path VARCHAR) → VARCHAR[]
parse_path(path VARCHAR, separator VARCHAR) → VARCHAR[]
```

Splits `path` into a list of its parts, directories first and the file name last; a leading root separator becomes its own element. `separator` picks the style: `'system'`, `'both_slash'` (the default), `'forward_slash'` or `'backslash'`.

```sql
SELECT parse_path('logs/2024/app.log');
```

```text
[logs, 2024, app.log]
```

## path_join

```text
path_join(path VARCHAR) → VARCHAR
```

Builds one path from `path` and the following parts, adding separators between them and removing `.` and `..` segments and repeated separators. Joining an absolute part onto a path it cannot belong to is an error.

```sql
SELECT path_join('data', 'raw', '2024.csv');
```

```text
data/raw/2024.csv
```

## prefix

```text
prefix(string VARCHAR, search_string VARCHAR) → BOOLEAN
```

Tests whether `string` begins with `search_string`. An empty `search_string` always matches.

```sql
SELECT prefix('database', 'data');
```

```text
true
```

## printf

```text
printf(format VARCHAR) → VARCHAR
```

Builds a string from the template `format` in the style of C's `printf`: each `%` specifier such as `%s`, `%d` or `%.2f` is replaced by the next argument.

```sql
SELECT printf('%s scored %d points', 'Ada', 97);
```

```text
Ada scored 97 points
```

## regexp_escape

```text
regexp_escape(string VARCHAR) → VARCHAR
```

Puts a backslash before every ASCII character of `string` other than letters, digits and `_`, so the result can be used as a regular expression that matches `string` literally.

```sql
SELECT regexp_escape('price: $5.00');
```

```text
price\:\ \$5\.00
```

## regexp_extract

```text
regexp_extract(string VARCHAR, regex VARCHAR) → VARCHAR
regexp_extract(string VARCHAR, regex VARCHAR, group INTEGER) → VARCHAR
regexp_extract(string VARCHAR, regex VARCHAR, group INTEGER, options VARCHAR) → VARCHAR
```

- `regexp_extract(string VARCHAR, regex VARCHAR) → VARCHAR`: Returns the first part of `string` matched by `regex`, or an empty string when nothing matches.
- `regexp_extract(string VARCHAR, regex VARCHAR, group INTEGER) → VARCHAR`: Finds the first match of `regex` in `string` and returns capture group number `group` of it (`0` is the whole match). The result is an empty string when there is no match. `group` must be a constant.
- `regexp_extract(string VARCHAR, regex VARCHAR, group INTEGER, options VARCHAR) → VARCHAR`: Finds the first match of `regex` in `string`, using the regex flags in `options`, and returns capture group number `group` of it (`0` is the whole match). Empty string when there is no match; `group` must be a constant.

```sql
SELECT regexp_extract('item-042-red', '\d+');
```

```text
042
```

```sql
SELECT regexp_extract('alice@example.com', '(\w+)@(\w+)', 2);
```

```text
example
```

```sql
SELECT regexp_extract('KEY=Value', '([a-z]+)=([a-z]+)', 2, 'i');
```

```text
Value
```

## regexp_extract_all

```text
regexp_extract_all(string VARCHAR, regex VARCHAR) → VARCHAR[]
regexp_extract_all(string VARCHAR, regex VARCHAR, group INTEGER) → VARCHAR[]
regexp_extract_all(string VARCHAR, regex VARCHAR, group INTEGER, options VARCHAR) → VARCHAR[]
```

Collects every non-overlapping match of `regex` in `string` into a list. For each match the list holds capture group `group` (default `0`, the whole match). `options` takes regex flags such as `'i'`.

```sql
SELECT regexp_extract_all('a=1, b=22, c=333', '(\w)=(\d+)', 2);
```

```text
[1, 22, 333]
```

## regexp_full_match

```text
regexp_full_match(string VARCHAR, regex VARCHAR) → BOOLEAN
regexp_full_match(string VARCHAR, regex VARCHAR, options VARCHAR) → BOOLEAN
```

Tests whether `regex` matches the whole of `string`, not just part of it. `options` takes regex flags such as `'i'`.

```sql
SELECT regexp_full_match('2024-06-30', '\d{4}-\d{2}-\d{2}');
```

```text
true
```

## regexp_matches

```text
regexp_matches(string VARCHAR, regex VARCHAR) → BOOLEAN
regexp_matches(string VARCHAR, regex VARCHAR, options VARCHAR) → BOOLEAN
```

Tests whether `regex` matches somewhere in `string`. Use `regexp_full_match` to require a match of the whole string. `options` takes regex flags such as `'i'`.

```sql
SELECT regexp_matches('order #1234 shipped', '#\d+');
```

```text
true
```

## regexp_replace

```text
regexp_replace(string VARCHAR, regex VARCHAR, replacement VARCHAR) → VARCHAR
regexp_replace(string VARCHAR, regex VARCHAR, replacement VARCHAR, options VARCHAR) → VARCHAR
```

Substitutes `replacement` for the first match of `regex` in `string`; pass `'g'` in `options` to substitute every match. Other flags such as `'i'` can go in `options` too.

```sql
SELECT regexp_replace('2024-06-30', '-', '/', 'g');
```

```text
2024/06/30
```

## regexp_split_to_table

```text
regexp_split_to_table(text, pattern)
```

Splits `text` at each match of the regular expression `pattern` and returns one row per part.

```sql
SELECT regexp_split_to_table('a1b22c', '\d+');
```

```text,no-check
a
b
c
```

```sql
SELECT regexp_split_to_table('a,b,,c', ',');
```

```text,no-check
a
b

c
```

## repeat

```text
repeat(string VARCHAR, count BIGINT) → VARCHAR
repeat(blob BLOB, count BIGINT) → BLOB
repeat(list T[], count BIGINT) → T[]
```

- `repeat(string VARCHAR, count BIGINT) → VARCHAR`: Returns `string` written `count` times in a row. A `count` of zero or less gives an empty string.
- `repeat(blob BLOB, count BIGINT) → BLOB`: Returns the bytes of `blob` repeated `count` times in a row.

```sql
SELECT repeat('ab', 3);
```

```text
ababab
```

```sql
SELECT repeat('\x01'::BLOB, 3);
```

```text
\x01\x01\x01
```

## replace

```text
replace(string VARCHAR, source VARCHAR, target VARCHAR) → VARCHAR
```

Returns `string` with every occurrence of `source` changed to `target`.

```sql
SELECT replace('2024-06-30', '-', '');
```

```text
20240630
```

## reverse

```text
reverse(string VARCHAR) → VARCHAR
```

Returns the characters of `string` in the opposite order. Grapheme clusters such as composite emoji stay intact.

```sql
SELECT reverse('stressed');
```

```text
desserts
```

## right

```text
right(string VARCHAR, count BIGINT) → VARCHAR
```

The last `count` characters of `string`. A negative `count` drops that many characters from the start instead.

```sql
SELECT right('PintailDB', 2);
```

```text
DB
```

## right_grapheme

```text
right_grapheme(string VARCHAR, count BIGINT) → VARCHAR
```

The last `count` grapheme clusters (characters as a reader sees them) of `string`.

```sql
SELECT right_grapheme('xyz👨‍👩‍👧', 2);
```

```text
z👨‍👩‍👧
```

## rpad

```text
rpad(string VARCHAR, count INTEGER, character VARCHAR) → VARCHAR
```

Makes `string` exactly `count` characters long: adds copies of `character` at the end when it is shorter, and keeps only the first `count` characters when it is longer.

```sql
SELECT rpad('id', 6, '.');
```

```text
id....
```

## rtrim

```text
rtrim(string VARCHAR) → VARCHAR
rtrim(string VARCHAR, characters VARCHAR) → VARCHAR
```

Strips from the end of `string` every trailing character that appears in `characters`. Without `characters`, spaces are stripped.

```sql
SELECT rtrim('    test  ');
```

```text
    test
```

```sql
SELECT rtrim('>>>>test<<', '><');
```

```text
>>>>test
```

## sha1

```text
sha1(value VARCHAR) → VARCHAR
sha1(blob BLOB) → VARCHAR
```

- `sha1(value VARCHAR) → VARCHAR`: Computes the SHA-1 digest of `value` and gives it as 40 lower-case hexadecimal characters.
- `sha1(blob BLOB) → VARCHAR`: Computes the SHA-1 digest of the bytes in `blob` and gives it as 40 lower-case hexadecimal characters.

```sql
SELECT sha1('pintail');
```

```text
f70c3857ab394d8ab6b5f40e67dd7056e80648d7
```

```sql
SELECT sha1('\x00\xFF'::BLOB);
```

```text
aa3e5dcdd77b153f2e59bd0d8794fde33cb4e486
```

## sha256

```text
sha256(value VARCHAR) → VARCHAR
sha256(blob BLOB) → VARCHAR
```

- `sha256(value VARCHAR) → VARCHAR`: Computes the SHA-256 digest of `value` and gives it as 64 lower-case hexadecimal characters.
- `sha256(blob BLOB) → VARCHAR`: Computes the SHA-256 digest of the bytes in `blob` and gives it as 64 lower-case hexadecimal characters.

```sql
SELECT sha256('pintail');
```

```text
49400da1e2c892bdcb2cf806ffe2ef2ec944a3d5b07ef898e653e1befa136742
```

```sql
SELECT sha256('\x00\xFF'::BLOB);
```

```text
06eb7d6a69ee19e5fbdf749018d3d2abfa04bcbd1365db312eb86dc7169389b8
```

## split_part

```text
split_part(string VARCHAR, delimiter VARCHAR, position BIGINT) → VARCHAR
split_part(string, delimiter, position)
```

Splits `string` at `delimiter` and returns the part at `position` (1-based; a negative `position` counts from the end). Returns an empty string when there is no such part, and NULL when any argument is NULL.

```sql
SELECT split_part('a;b;c', ';', 2);
```

```text,no-check
b
```

```sql
SELECT split_part('a;b;c', ';', -1);
```

```text,no-check
c
```

## starts_with

```text
starts_with(string VARCHAR, search_string VARCHAR) → BOOLEAN
```

Operator form of `starts_with`: `true` when `string` begins with `search_string`.

```sql
SELECT 'database' ^@ 'data';
```

```text
true
```

## string_split

```text
string_split(string VARCHAR, separator VARCHAR) → VARCHAR[]
```

Cuts `string` at every occurrence of `separator` and returns the pieces as a list of `VARCHAR`. Adjacent separators produce empty strings; an empty `separator` splits into single characters.

Also: `str_split`, `string_to_array`, `split`.

```sql
SELECT string_split('2024/06/30', '/');
```

```text
[2024, 06, 30]
```

## string_split_regex

```text
string_split_regex(string VARCHAR, regex VARCHAR) → VARCHAR[]
string_split_regex(string VARCHAR, regex VARCHAR, options VARCHAR) → VARCHAR[]
```

Cuts `string` wherever the regular expression `regex` matches and returns the pieces as a list. `options` takes regex flags such as `'i'` for case-insensitive matching.

Also: `str_split_regex`, `regexp_split_to_array`.

```sql
SELECT string_split_regex('one, two;three', '[,;] ?');
```

```text
[one, two, three]
```

## strip_accents

```text
strip_accents(string VARCHAR) → VARCHAR
```

Removes diacritical marks from the letters in `string`, leaving the base letters, e.g. `é` becomes `e`.

```sql
SELECT strip_accents('café crème brûlée');
```

```text
cafe creme brulee
```

## strlen

```text
strlen(string VARCHAR) → BIGINT
```

The size of `string` in bytes of UTF-8. Characters outside ASCII take more than one byte each.

```sql
SELECT strlen('naïve');
```

```text
6
```

## substring

```text
substring(string VARCHAR, start BIGINT) → VARCHAR
substring(string VARCHAR, start BIGINT, length BIGINT) → VARCHAR
```

Takes the part of `string` that begins at character position `start` (the first character is position 1). With `length`, at most that many characters are returned; without it, the rest of the string is.

Also: `substr`.

```sql
SELECT substring('Hello', 2);
```

```text
ello
```

```sql
SELECT substring('Hello', 2, 2);
```

```text
el
```

## substring_grapheme

```text
substring_grapheme(string VARCHAR, start BIGINT) → VARCHAR
substring_grapheme(string VARCHAR, start BIGINT, length BIGINT) → VARCHAR
```

Like `substring`, but positions and `length` count grapheme clusters (characters as a reader sees them) rather than code points. Position 1 is the first cluster; without `length` the rest of the string is returned.

```sql
SELECT substring_grapheme('🦆🤦🏼‍♂️🤦🏽‍♀️🦆', 3);
```

```text
🤦🏽‍♀️🦆
```

```sql
SELECT substring_grapheme('🦆🤦🏼‍♂️🤦🏽‍♀️🦆', 3, 2);
```

```text
🤦🏽‍♀️🦆
```

## suffix

```text
suffix(string VARCHAR, search_string VARCHAR) → BOOLEAN
```

Tests whether the last characters of `string` are exactly `search_string`.

Also: `ends_with`.

```sql
SELECT suffix('report.pdf', '.pdf');
```

```text
true
```

## to_base

```text
to_base(number BIGINT, radix INTEGER, min_length INTEGER) → VARCHAR
```

Writes the non-negative integer `number` in base `radix` (2 to 36), with upper-case letters for digits above 9. When `min_length` is given, the result is padded with leading zeros to that length.

```sql
SELECT to_base(255, 16, 4);
```

```text
00FF
```

## translate

```text
translate(string VARCHAR, from VARCHAR, to VARCHAR) → VARCHAR
```

Maps characters one by one: each character of `string` found at some position in `from` becomes the character at the same position in `to`. Characters of `from` with no counterpart in `to` are removed.

```sql
SELECT translate('hello world', 'lo', '01');
```

```text
he001 w1r0d
```

## trim

```text
trim(string VARCHAR) → VARCHAR
trim(string VARCHAR, characters VARCHAR) → VARCHAR
```

Strips characters that appear in `characters` from both ends of `string`. Without `characters`, spaces are stripped.

```sql
SELECT trim('    test  ');
```

```text
test
```

```sql
SELECT trim('>>>>test<<', '><');
```

```text
test
```

## unbin

```text
unbin(value VARCHAR) → BLOB
```

Reads `value` as a string of binary digits and returns the bytes it spells as a `BLOB`. Any character other than `0` or `1` is an error.

Also: `from_binary`.

```sql
SELECT unbin('01000001');
```

```text
A
```

## unhex

```text
unhex(value VARCHAR) → BLOB
```

Reads `value` as hexadecimal digits, two per byte, and returns those bytes as a `BLOB`. Any non-hex character is an error.

Also: `from_hex`.

```sql
SELECT unhex('48690A');
```

```text
Hi\x0A
```

## unicode

```text
unicode(string VARCHAR) → INTEGER
```

The Unicode code point of the first character of `string`, as an `INTEGER`. An empty string gives `-1` and `NULL` gives `NULL`.

Also: `ord`.

```sql
SELECT [unicode('€'), unicode('A'), unicode('')];
```

```text
[8364, 65, -1]
```

## upper

```text
upper(string VARCHAR) → VARCHAR
```

Returns `string` with every letter changed to its upper-case form. Each character gives one character, e.g. `ß` becomes `ẞ`.

Also: `ucase`.

```sql
SELECT upper('Grüße, world');
```

```text
GRÜẞE, WORLD
```

## url_decode

```text
url_decode(string VARCHAR) → VARCHAR
```

Reverses percent-encoding: each `%XX` sequence in `string` becomes the byte it names, and `+` becomes a space.

```sql
SELECT url_decode('caf%C3%A9%20au%20lait');
```

```text
café au lait
```

## url_encode

```text
url_encode(string VARCHAR) → VARCHAR
```

Percent-encodes `string` for use in a URL: every byte outside letters, digits and `-`, `_`, `.`, `~` becomes `%` followed by two hex digits.

```sql
SELECT url_encode('a b&c=d/é');
```

```text
a%20b%26c%3Dd%2F%C3%A9
```
