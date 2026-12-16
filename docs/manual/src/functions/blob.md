# Blob functions

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers off -->

Functions on binary data (BLOB). The result of each example is shown under it.

| Function | Description |
|---|---|
| [`decode`](#decode) | Turns the bytes of `blob` into `VARCHAR` text. |
| [`encode`](#encode) | Returns the bytes of `string` as a `BLOB`, in UTF-8. |
| [`from_base64`](#from_base64) | Decodes base64 text in `string` and returns the bytes as a `BLOB`. |
| [`to_base64`](#to_base64) | Encodes the bytes of `blob` as base64 text. |

## decode

```text
decode(blob BLOB) → VARCHAR
decode(blob BLOB, error_option VARCHAR) → VARCHAR
```

Turns the bytes of `blob` into `VARCHAR` text. `error_option` says what to do with bytes that are not valid UTF-8: `'strict'` (the default) raises an error, `'replace'` puts `?` in their place, and `'ignore'` drops them.

```sql
SELECT decode('\xC3\xBC'::BLOB);
```

```text
ü
```

```sql
SELECT decode('\xA0'::BLOB, 'replace');
```

```text
?
```

```sql
SELECT decode('\xA0'::BLOB, 'ignore');
```

```text

```

## encode

```text
encode(string VARCHAR) → BLOB
```

Returns the bytes of `string` as a `BLOB`, in UTF-8. Bytes outside ASCII are shown as `\x` escapes.

```sql
SELECT encode('café');
```

```text
caf\xC3\xA9
```

## from_base64

```text
from_base64(string VARCHAR) → BLOB
```

Decodes base64 text in `string` and returns the bytes as a `BLOB`.

```sql
SELECT from_base64('aGkh');
```

```text
hi!
```

## to_base64

```text
to_base64(blob BLOB) → VARCHAR
```

Encodes the bytes of `blob` as base64 text.

Also: `base64`.

```sql
SELECT to_base64('hi!'::BLOB);
```

```text
aGkh
```
