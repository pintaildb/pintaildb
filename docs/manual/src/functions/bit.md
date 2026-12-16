# Bit string functions

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers off -->

Functions on bit strings (BIT). The result of each example is shown under it.

| Function | Description |
|---|---|
| [`bit_position`](#bit_position) | Finds `substring` in `bitstring` and returns where its first match starts, counting the leftmost bit as 1. |
| [`bitstring`](#bitstring) | Left-pads `bitstring` with zero bits until it is `length` bits long. |
| [`bitstring_byte_comparable`](#bitstring_byte_comparable) | Turns `bitstring` into a `BLOB` key that sorts in the same order as the bit strings, so keys can be compared byte by byte. |
| [`get_bit`](#get_bit) | Returns the bit at position `index` of `bitstring` as 0 or 1. |
| [`set_bit`](#set_bit) | Returns a copy of `bitstring` with the bit at position `index` set to `new_value` (0 or 1). |

## bit_position

```text
bit_position(substring BIT, bitstring BIT) → INTEGER
```

Finds `substring` in `bitstring` and returns where its first match starts, counting the leftmost bit as 1. Gives 0 when there is no match.

```sql
SELECT bit_position('11'::BIT, '0100110'::BIT);
```

```text
5
```

## bitstring

```text
bitstring(bitstring VARCHAR, length INTEGER) → BIT
bitstring(bitstring BIT, length INTEGER) → BIT
```

Left-pads `bitstring` with zero bits until it is `length` bits long.

```sql
SELECT bitstring('101'::BIT, 8);
```

```text
00000101
```

## bitstring_byte_comparable

```text
bitstring_byte_comparable(bitstring BIT) → BLOB
```

Turns `bitstring` into a `BLOB` key that sorts in the same order as the bit strings, so keys can be compared byte by byte.

```sql
SELECT bitstring_byte_comparable('101'::BIT);
```

```text
\x03\x02\x03
```

## get_bit

```text
get_bit(bitstring BIT, index INTEGER) → INTEGER
```

Returns the bit at position `index` of `bitstring` as 0 or 1. Positions count from 0 at the leftmost bit.

```sql
SELECT get_bit('10110'::BIT, 0);
```

```text
1
```

## set_bit

```text
set_bit(bitstring BIT, index INTEGER, new_value INTEGER) → BIT
```

Returns a copy of `bitstring` with the bit at position `index` set to `new_value` (0 or 1). Positions count from 0 at the leftmost bit.

```sql
SELECT set_bit('10110'::BIT, 4, 1);
```

```text
10111
```
