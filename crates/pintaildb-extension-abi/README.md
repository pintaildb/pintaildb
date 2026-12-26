# pintaildb-extension-abi

The binary interface between PintailDB and its loadable extensions, as Rust types and a C header.

## Do you need this crate?

- **To write an extension in Rust,** no: use [`pintaildb-extension`](../pintaildb-extension/), a safe API over this one.
- **To write one in C, C++ or another language,** use the header in this crate,
  [`include/pintaildb_extension.h`](include/pintaildb_extension.h).
- **To write a tool that reads extension files,** use its `footer` module.

```bash
cargo add pintaildb-extension-abi
```

## Examples

### Check whether an extension fits

An extension runs on a PintailDB with the same major interface version and the same or a newer minor one:

```rust
use pintaildb_extension_abi::{abi_version, compatible};

let host = abi_version(1, 5);
assert!(compatible(host, abi_version(1, 2)));
assert!(!compatible(host, abi_version(1, 6))); // needs a newer PintailDB
assert!(!compatible(host, abi_version(2, 0)));
```

### Read what an extension file says about itself

The last 512 bytes of a `.pintaildb_extension` file name the extension, its version and its platform:

```rust
use pintaildb_extension_abi::footer::Footer;

// Here a footer made in memory; for a file, pass the bytes of std::fs::read(path)
let bytes = Footer::new("textstats", "0.1.0").encode().unwrap();

let footer = Footer::decode(&bytes).unwrap();
println!("{} {} for {}", footer.name, footer.version, footer.platform);
assert!(footer.is_unsigned());
```

## Learn more

- [Writing an extension](https://pintaildb.github.io/pintaildb/extensions/writing/)
- [The extension file format](https://pintaildb.github.io/pintaildb/extensions/file-format/)
- [API documentation](https://docs.rs/pintaildb-extension-abi)
- [`DESIGN.md`](DESIGN.md): the rules of the interface, and what each file does
