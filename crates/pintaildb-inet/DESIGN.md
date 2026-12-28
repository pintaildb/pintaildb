# pintaildb-inet: design

For people working on the crate. To use it, see [`README.md`](README.md).

The `INET` type for PintailDB: an IPv4 or IPv6 address with its prefix length, as in `'192.168.0.0/16'::INET`. It
adds the type with its casts to and from VARCHAR; the functions `host`, `family`, `netmask`, `network` and
`broadcast`; `+` and `-` with an integer to move an address; the containment operators `<<=` and `>>=`; and the
string functions `html_escape` and `html_unescape`. `register` puts the type and functions on a database's
`UserFunctions` (`pintaildb-core`'s registry for functions added at run time) and registers the text casts with
`pintaildb-common` for the whole process. `pintaildb-database` calls it on every new database when built with the `inet`
feature.

## How a value is stored

```
'2001:db8::1/64'
  │  ipaddress::IpAddress parse (IPv4 dotted quad, or IPv6 with :: and an embedded IPv4 tail)
  ▼
IpAddress { ip_type: 1 | 2, address: u128, mask: u16 }
  │  functions::to_compat: IPv6 address with its top bit flipped, stored as signed
  ▼
STRUCT(ip_type UTINYINT, address HUGEINT, mask USMALLINT)  named INET
```

Every function reads the three fields from their typed vectors (`InetRows`), works on `IpAddress`, and writes the
three fields back (`write_inets`).

## Design

**INET is a named STRUCT.** `inet_type()` is `STRUCT(ip_type, address, mask)` with the alias `INET`. Because it is an
ordinary struct, the engine stores it in database files, compares, sorts, groups and hashes it with no code here.
Ordering is the struct's: by family first (IPv4 before IPv6), then address, then prefix length.

**The stored address sorts like the real one.** The address field is a signed HUGEINT. An IPv6 address is stored
with its top bit flipped, so that the signed order of the field is the unsigned order of the addresses; an IPv4
address is stored as it is. `from_compat` / `to_compat` convert at the edges, and the functions work on the
unsigned value.

**The text casts are registered for the process.** `InetText` implements `pintaildb-common`'s `ExtensionTypeText`, and
`register` hands it to `register_extension_type`. Casts of nested values (a LIST of INET, a STRUCT holding one)
and the text of query results then use it too. `TRY_CAST` gives NULL for a string that is not an address; `CAST`
gives the error of the first one.

**Parsing and formatting are written out.** `ipaddress.rs` parses and prints addresses itself rather than through
the system's `inet_pton` / `inet_ntop`, so results are the same on every platform and errors say what is wrong with
the input. IPv6 output compresses the longest run of two or more zero groups to `::`.

**HTML unescaping uses the full table of named references.** `html_unescape` decodes the 2,231 HTML5 named
character references in `charref.rs`, and decimal and hex references. A numeric reference to a C1 control is read
as Windows-1252, and one to a control character or a noncharacter is dropped.
`html_escape` escapes `&`, `<` and `>`, and with its second argument true (the default) also `"` and `'`.

## Where to add things

| To add | Start in |
|---|---|
| a function on INET | a kernel in `src/functions.rs` using `InetRows` and `write_inets`, and its entry in `register` in `src/lib.rs` |
| an address format or rule | `IpAddress` in `src/ipaddress.rs` |

## Files

Every source file, with what it holds.

| File | What it does |
|---|---|
| `src/lib.rs` | `register`: adds the `INET` type, its casts, the scalar functions and the `+`, `-`, `<<=` and `>>=` overloads; re-exports `inet_type` |
| `src/ipaddress.rs` | `IpAddress`: parsing and formatting IPv4 and IPv6 addresses with a prefix length, and the masks of its network (`IP_ADDRESS_V4`, `IP_ADDRESS_V6`, the default masks) |
| `src/functions.rs` | `inet_type`, `InetRows`, `write_inets` and the casts and functions on the struct's typed fields: `InetText` (text to and from INET), `host`, `family`, `netmask`, `network`, `broadcast`, `add_function`, `subtract_function`, `contains_left`, `contains_right` |
| `src/escape.rs` | `html_escape` and `html_unescape` |
| `src/charref.rs` | `NAMED`: the table of HTML5 named character references (2,231 entries) that `html_unescape` decodes |
