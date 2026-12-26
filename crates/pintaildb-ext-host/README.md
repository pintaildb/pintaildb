# pintaildb-ext-host

Loads extensions into PintailDB, and has the command-line tool `pintaildb-pack`, which makes and signs extension files.

## Do you need this crate?

- **To load extensions,** no: it is built into [`pintaildb`](../pintaildb/), where you use `LOAD` in SQL.
- **To write extensions,** install its tool, `pintaildb-pack`. The extension itself is written with
  [`pintaildb-extension`](../pintaildb-extension/).

```bash
cargo install pintaildb-ext-host --bin pintaildb-pack
```

## Examples

### Pack and load an extension

Give `pintaildb-pack` the built library, the file to write, and the extension's name and version. The file is for the
platform the tool runs on:

```bash
pintaildb-pack target/release/libtextstats.so textstats.pintaildb_extension textstats 0.1.0
```

```sql
SET allow_unsigned_extensions = true;
LOAD 'textstats.pintaildb_extension';
```

### Sign it

Make a key pair once, and pack with it. Users who trust the printed public key can load the file without allowing
unsigned extensions:

```bash
pintaildb-pack keygen textstats.key
pintaildb-pack target/release/libtextstats.so textstats.pintaildb_extension textstats 0.1.0 --sign textstats.key
pintaildb-pack info textstats.pintaildb_extension
```

They add the key to the setting `trusted_extension_keys`.

### Check a file from Rust

`check_file` reads a file and verifies its platform and signature, without running any of its code:

```rust,no_run
use pintaildb_ext_host::{LoadPolicy, check_file};
use std::path::Path;

let policy = LoadPolicy { allow_unsigned: true, ..Default::default() };
let file = check_file(Path::new("textstats.pintaildb_extension"), &policy).unwrap();
println!("{} {}, signed: {}", file.footer.name, file.footer.version, file.signed_by.is_some());
```

## Learn more

- [Writing an extension](https://pintaildb.github.io/pintaildb/extensions/writing/)
- [API documentation](https://docs.rs/pintaildb-ext-host)
- [`DESIGN.md`](DESIGN.md): how an extension is checked and loaded, and what each file does
