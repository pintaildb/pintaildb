//! `pintaildb-pack`: makes `.pintaildb_extension` files, and signs them.
//!
//! ```text
//! pintaildb-pack LIBRARY OUTPUT NAME VERSION [--sign KEY]   pack a library, signed with KEY if given
//! pintaildb-pack keygen KEY                                 make a key pair: the private key in KEY
//! pintaildb-pack pubkey KEY                                 print the public key of KEY
//! pintaildb-pack sign FILE KEY                              sign an extension file again, in place
//! pintaildb-pack info FILE                                  show an extension file's footer and signature
//! ```
//!
//! KEY is a PEM file of an ed25519 private key, as `keygen` or `openssl genpkey -algorithm ed25519` writes it.

use std::path::Path;
use std::process::exit;

use pintaildb_ext_host::footer::Footer;
use pintaildb_ext_host::signing::{self, Signature, SigningKey};

const USAGE: &str = "usage:
  pintaildb-pack LIBRARY OUTPUT NAME VERSION [--sign KEY]   pack a library, signed with KEY if given
  pintaildb-pack keygen KEY                                 make a key pair: the private key in KEY
  pintaildb-pack pubkey KEY                                 print the public key of KEY
  pintaildb-pack sign FILE KEY                              sign an extension file again, in place
  pintaildb-pack info FILE                                  show an extension file's footer and signature";

fn fail(message: impl std::fmt::Display) -> ! {
    eprintln!("pintaildb-pack: {message}");
    exit(1);
}

fn read_key(path: &str) -> SigningKey {
    let pem = std::fs::read_to_string(path).unwrap_or_else(|e| fail(format!("could not read the key \"{path}\": {e}")));
    SigningKey::from_pem(&pem).unwrap_or_else(|e| fail(format!("\"{path}\": {}", e.message)))
}

/// Writes a new private key to `path`, which must not exist, readable by its owner only.
fn keygen(path: &str) {
    let pem = signing::generate_key().unwrap_or_else(|e| fail(e.message));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options
        .open(path)
        .and_then(|mut file| std::io::Write::write_all(&mut file, pem.as_bytes()));
    if let Err(e) = written {
        fail(format!("could not write the key \"{path}\": {e}"));
    }
    let key = SigningKey::from_pem(&pem).unwrap_or_else(|e| fail(e.message));
    println!("{}", signing::key_to_text(&key.public_key()));
    eprintln!(
        "The private key is in {path}: keep it secret, and out of your repository. The line above is the public key, \
         which users add to trusted_extension_keys."
    );
}

fn info(path: &str) {
    let bytes = std::fs::read(path).unwrap_or_else(|e| fail(format!("could not read \"{path}\": {e}")));
    let footer = Footer::decode(&bytes).unwrap_or_else(|why| fail(format!("\"{path}\": {why}")));
    println!("name:        {}", footer.name);
    println!("version:     {}", footer.version);
    println!("platform:    {}", footer.platform);
    let (major, minor) = pintaildb_extension_abi::split_abi_version(footer.abi_version);
    println!("abi version: {major}.{minor}");
    match signing::verify(&bytes) {
        Ok(Signature::Unsigned) => println!("signature:   none"),
        Ok(Signature::Valid(key)) => println!("signature:   valid, by the key {}", signing::key_to_text(&key)),
        Err(why) => {
            println!("signature:   INVALID: {why}");
            exit(1);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["keygen", key] => keygen(key),
        ["pubkey", key] => println!("{}", signing::key_to_text(&read_key(key).public_key())),
        ["info", file] => info(file),
        ["sign", file, key] => {
            let key = read_key(key);
            let mut bytes = std::fs::read(file).unwrap_or_else(|e| fail(format!("could not read \"{file}\": {e}")));
            signing::sign(&mut bytes, &key).unwrap_or_else(|e| fail(format!("\"{file}\": {}", e.message)));
            std::fs::write(file, bytes).unwrap_or_else(|e| fail(format!("could not write \"{file}\": {e}")));
        }
        [library, output, name, version, rest @ ..] => {
            let key = match rest {
                [] => None,
                ["--sign", key] => Some(read_key(key)),
                _ => fail(format!("unexpected arguments: {}\n{USAGE}", rest.join(" "))),
            };
            pintaildb_ext_host::pack(Path::new(library), Path::new(output), name, version, key.as_ref())
                .unwrap_or_else(|e| fail(e.message));
        }
        _ => {
            eprintln!("{USAGE}");
            exit(2);
        }
    }
}
