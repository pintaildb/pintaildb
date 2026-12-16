//! The footer of a `.pintaildb_extension` file: the platform's shared library with these [`FOOTER_SIZE`] bytes
//! appended, which the host reads before it loads any code.
//!
//! | bytes      | what                                                            |
//! |------------|-----------------------------------------------------------------|
//! | 0..4       | the footer's format, [`FOOTER_FORMAT`], little-endian           |
//! | 4..8       | the ABI version the extension was built for, little-endian      |
//! | 8..72      | the extension's name, UTF-8, padded with NUL bytes              |
//! | 72..136    | the extension's version                                         |
//! | 136..200   | the platform it was built for ([`crate::platform`])             |
//! | 200..456   | the signature ([below](#the-signature)); all zero if unsigned   |
//! | 456..504   | reserved, zero                                                  |
//! | 504..512   | [`FOOTER_MAGIC`]                                                |

//!
//! # The signature
//!
//! A signed extension's signature slot holds:
//!
//! | bytes  | what                                                                   |
//! |--------|------------------------------------------------------------------------|
//! | 0      | the scheme, [`SCHEME_ED25519`]                                         |
//! | 1..33  | the signer's ed25519 public key                                        |
//! | 33..97 | the ed25519 signature of the whole file, with the signature slot zero  |
//! | 97..   | zero                                                                   |
//!
//! The signature covers the library and every field of the footer, so changing any byte of the file but the
//! signature itself makes it fail to verify.

/// The size of the footer.
pub const FOOTER_SIZE: usize = 512;
/// The last bytes of an extension file.
pub const FOOTER_MAGIC: [u8; 8] = *b"PINTAILX";
/// The format of the footer this crate writes and reads.
pub const FOOTER_FORMAT: u32 = 1;
/// The longest name, version or platform a footer holds.
pub const FIELD_SIZE: usize = 64;
/// The size of the signature slot.
pub const SIGNATURE_SIZE: usize = 256;

/// The signature scheme of a signed extension: ed25519 (the first byte of the signature slot).
pub const SCHEME_ED25519: u8 = 1;
/// Where the signature slot starts, from the start of the footer.
pub const SIGNATURE_OFFSET: usize = SIGNATURE;
const ED25519_KEY: std::ops::Range<usize> = 1..33;
const ED25519_SIGNATURE: std::ops::Range<usize> = 33..97;

const NAME: usize = 8;
const VERSION: usize = NAME + FIELD_SIZE;
const PLATFORM: usize = VERSION + FIELD_SIZE;
const SIGNATURE: usize = PLATFORM + FIELD_SIZE;
const MAGIC: usize = FOOTER_SIZE - FOOTER_MAGIC.len();

/// What a footer says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Footer {
    pub abi_version: u32,
    pub name: String,
    pub version: String,
    pub platform: String,
    /// all zero if the extension is not signed
    pub signature: Vec<u8>,
}

impl Footer {
    /// A footer of an unsigned extension for this platform and ABI.
    pub fn new(name: &str, version: &str) -> Self {
        Footer {
            abi_version: crate::ABI_VERSION,
            name: name.to_string(),
            version: version.to_string(),
            platform: crate::platform().to_string(),
            signature: vec![0; SIGNATURE_SIZE],
        }
    }

    /// Whether the signature slot is empty.
    pub fn is_unsigned(&self) -> bool {
        self.signature.iter().all(|&b| b == 0)
    }

    /// The signature scheme: 0 if unsigned, [`SCHEME_ED25519`], or another this crate does not know.
    pub fn scheme(&self) -> u8 {
        if self.is_unsigned() { 0 } else { self.signature[0] }
    }

    /// The public key and signature of an ed25519 signature; `None` if the slot holds none.
    pub fn ed25519(&self) -> Option<([u8; 32], [u8; 64])> {
        if self.scheme() != SCHEME_ED25519 {
            return None;
        }
        let key = self.signature[ED25519_KEY].try_into().ok()?;
        let signature = self.signature[ED25519_SIGNATURE].try_into().ok()?;
        Some((key, signature))
    }

    /// Fills the signature slot with an ed25519 `key` and `signature`.
    pub fn set_ed25519(&mut self, key: &[u8; 32], signature: &[u8; 64]) {
        self.signature = vec![0; SIGNATURE_SIZE];
        self.signature[0] = SCHEME_ED25519;
        self.signature[ED25519_KEY].copy_from_slice(key);
        self.signature[ED25519_SIGNATURE].copy_from_slice(signature);
    }

    /// The footer's bytes; an error if a field is too long.
    pub fn encode(&self) -> Result<[u8; FOOTER_SIZE], String> {
        let mut out = [0u8; FOOTER_SIZE];
        out[0..4].copy_from_slice(&FOOTER_FORMAT.to_le_bytes());
        out[4..8].copy_from_slice(&self.abi_version.to_le_bytes());
        for (at, what, text) in [
            (NAME, "name", &self.name),
            (VERSION, "version", &self.version),
            (PLATFORM, "platform", &self.platform),
        ] {
            if text.len() > FIELD_SIZE || text.contains('\0') {
                return Err(format!("the extension's {what} \"{text}\" does not fit in its footer"));
            }
            out[at..at + text.len()].copy_from_slice(text.as_bytes());
        }
        if self.signature.len() > SIGNATURE_SIZE {
            return Err("the signature does not fit in the footer".to_string());
        }
        out[SIGNATURE..SIGNATURE + self.signature.len()].copy_from_slice(&self.signature);
        out[MAGIC..].copy_from_slice(&FOOTER_MAGIC);
        Ok(out)
    }

    /// The footer at the end of `bytes` (the last [`FOOTER_SIZE`] bytes of a file, or all of it); an error if there
    /// is none.
    pub fn decode(bytes: &[u8]) -> Result<Footer, String> {
        if bytes.len() < FOOTER_SIZE || bytes[bytes.len() - FOOTER_MAGIC.len()..] != FOOTER_MAGIC {
            return Err("it has no PintailDB extension footer".to_string());
        }
        let footer = &bytes[bytes.len() - FOOTER_SIZE..];
        let word = |at: usize| u32::from_le_bytes(footer[at..at + 4].try_into().expect("4 bytes"));
        let format = word(0);
        if format != FOOTER_FORMAT {
            return Err(format!(
                "its footer has format {format}, this PintailDB reads format {FOOTER_FORMAT}"
            ));
        }
        let text = |at: usize, what: &str| -> Result<String, String> {
            let field = &footer[at..at + FIELD_SIZE];
            let end = field.iter().position(|&b| b == 0).unwrap_or(FIELD_SIZE);
            String::from_utf8(field[..end].to_vec()).map_err(|_| format!("the {what} in its footer is not UTF-8"))
        };
        Ok(Footer {
            abi_version: word(4),
            name: text(NAME, "name")?,
            version: text(VERSION, "version")?,
            platform: text(PLATFORM, "platform")?,
            signature: footer[SIGNATURE..SIGNATURE + SIGNATURE_SIZE].to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let footer = Footer::new("demo", "0.1.0");
        let mut file = b"library bytes".to_vec();
        file.extend_from_slice(&footer.encode().unwrap());
        let read = Footer::decode(&file).unwrap();
        assert_eq!(read, footer);
        assert!(read.is_unsigned());
        assert!(Footer::decode(b"library bytes").is_err());
        let long = Footer::new(&"x".repeat(65), "1");
        assert!(long.encode().is_err());
    }

    #[test]
    fn ed25519_slot() {
        let mut footer = Footer::new("demo", "0.1.0");
        assert_eq!((footer.scheme(), footer.ed25519()), (0, None));
        footer.set_ed25519(&[7; 32], &[9; 64]);
        let read = Footer::decode(&footer.encode().unwrap()).unwrap();
        assert_eq!(read.scheme(), SCHEME_ED25519);
        assert_eq!(read.ed25519(), Some(([7; 32], [9; 64])));
        footer.signature[0] = 2;
        assert_eq!((footer.scheme(), footer.ed25519()), (2, None));
    }
}
