# pintaildb-ext-host: design

For people working on the crate. To use it, see [`README.md`](README.md).

`pintaildb-ext-host` loads PintailDB extensions: it checks a `.pintaildb_extension` file's footer, opens the library,
runs its entry point with the host's function table (`HostApi`), and turns what the extension registers into the
engine's user functions, replacement scans and settings. It is the host side of `pintaildb-extension-abi`; the
`unsafe` of that side lives here. [`pintaildb-database`](../pintaildb-database/DESIGN.md) uses it for `LOAD 'path'` and to
register the extensions it links in (`load_static`).

- **`check_file(path, policy)`** reads the file before any code runs: the footer's magic, ABI version and platform,
  and the signature. A signature that does not verify is always refused; a file signed by a key of the
  `LoadPolicy`'s trusted keys loads, and any other file needs `allow_unsigned_extensions`.
- **`load(path, registrar, policy)`** opens the library (once per process: it is never unloaded), runs its entry
  point, and checks that the code's name is the footer's before anything is registered. A signed file is opened
  from a private copy of the bytes that were checked, so it cannot be swapped after the check.
- **`signing`**: ed25519 key pairs as PKCS#8 PEM files, `sign` and `verify` of a file's bytes, and public keys as
  64 hexadecimal digits.
- **`load_static(entry, registrar)`** runs the entry point of an extension linked into PintailDB.
- **`Registrar`** is where registrations go: the database's `UserFunctions`, and callbacks that add a replacement
  scan or a setting.
- **`pack(library, output, name, version, key)`**, and the binary `pintaildb-pack LIBRARY OUTPUT NAME VERSION
  [--sign KEY]`, append the footer to a built library, signed if a key is given. The binary also has `keygen`,
  `pubkey`, `sign` and `info`.

A panic of the extension never unwinds into the engine, nor a panic of the host into the extension: both sides
run the other's code inside `catch_unwind`, and a panic becomes an error of the query.

## Files

| File | What it holds |
|---|---|
| [`src/lib.rs`](src/lib.rs) | `check_file`, `pack`, `load`, `load_static`, `Registrar`, the `register_*` functions and the `HostApi` table |
| [`src/wrap.rs`](src/wrap.rs) | the engine's function traits over the extension's callbacks: scalar, table, aggregate and copy functions |
| [`src/vector.rs`](src/vector.rs) | `HostVector`, the handle of a vector an extension sees, and the vector functions of `HostApi` |
| [`src/signing.rs`](src/signing.rs) | keys, `sign` and `verify`, and the PEM and hexadecimal forms of keys |
| [`src/files.rs`](src/files.rs) | the file functions of `HostApi`, on the engine's file system |
| [`src/bin/pack.rs`](src/bin/pack.rs) | `pintaildb-pack` |
