//! Signatures of extension files: ed25519 over the whole file with its signature slot zero (see
//! [`pintaildb_extension_abi::footer`]). A key pair is kept as a PKCS#8 PEM file, the format of
//! `openssl genpkey -algorithm ed25519`; a public key is written as 64 hexadecimal digits.

use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_extension_abi::footer::{FOOTER_SIZE, Footer, SCHEME_ED25519, SIGNATURE_OFFSET, SIGNATURE_SIZE};
use ring::rand::SystemRandom;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};

/// An ed25519 public key.
pub type PublicKey = [u8; 32];

/// The keys of PintailDB's own extensions, trusted by every PintailDB as well as those of
/// `trusted_extension_keys`. None yet: PintailDB publishes no signed extensions.
pub const BUILT_IN_KEYS: &[PublicKey] = &[];

const PEM_BEGIN: &str = "-----BEGIN PRIVATE KEY-----";
const PEM_END: &str = "-----END PRIVATE KEY-----";

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

/// A new key pair, as the text of a PEM file.
pub fn generate_key() -> Result<String> {
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
        .map_err(|_| Error::new(ErrorKind::Internal, "could not generate an ed25519 key"))?;
    let encoded = base64_encode(pkcs8.as_ref());
    let mut pem = format!("{PEM_BEGIN}\n");
    for line in encoded.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(line).expect("base64 is ASCII"));
        pem.push('\n');
    }
    pem.push_str(PEM_END);
    pem.push('\n');
    Ok(pem)
}

/// A signing key read from the text of a PEM file of an ed25519 private key.
pub struct SigningKey(Ed25519KeyPair);

impl SigningKey {
    pub fn from_pem(pem: &str) -> Result<SigningKey> {
        let (Some(begin), Some(end)) = (pem.find(PEM_BEGIN), pem.find(PEM_END)) else {
            return Err(invalid(format!(
                "not a PEM private key: it has no \"{PEM_BEGIN}\" and \"{PEM_END}\" lines"
            )));
        };
        if end < begin {
            return Err(invalid("not a PEM private key: its lines are out of order"));
        }
        let body: String = pem[begin + PEM_BEGIN.len()..end].split_whitespace().collect();
        let der = base64_decode(&body).ok_or_else(|| invalid("not a PEM private key: its body is not base64"))?;
        // `maybe_unchecked` reads the PKCS#8 v1 files OpenSSL writes, as well as the v2 files of `generate_key`
        Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der)
            .map(SigningKey)
            .map_err(|_| invalid("not an ed25519 private key"))
    }

    pub fn public_key(&self) -> PublicKey {
        self.0
            .public_key()
            .as_ref()
            .try_into()
            .expect("an ed25519 public key has 32 bytes")
    }
}

/// `key` as 64 lowercase hexadecimal digits.
pub fn key_to_text(key: &PublicKey) -> String {
    key.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A public key written as 64 hexadecimal digits.
pub fn parse_public_key(text: &str) -> Result<PublicKey> {
    let text = text.trim();
    let bad = || {
        invalid(format!(
            "\"{text}\" is not an ed25519 public key: it must be 64 hexadecimal digits"
        ))
    };
    if text.len() != 64 || !text.is_ascii() {
        return Err(bad());
    }
    let mut key = [0u8; 32];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).map_err(|_| bad())?;
    }
    Ok(key)
}

/// The footer of `file`, the bytes of an extension file.
fn footer_of(file: &[u8]) -> Result<Footer> {
    Footer::decode(file).map_err(invalid)
}

/// `file` with its signature slot zero: what a signature signs.
fn message(file: &[u8]) -> Vec<u8> {
    let mut message = file.to_vec();
    let start = file.len() - FOOTER_SIZE + SIGNATURE_OFFSET;
    message[start..start + SIGNATURE_SIZE].fill(0);
    message
}

/// Signs `file`, the bytes of an extension file, with `key`, replacing any signature it had.
pub fn sign(file: &mut [u8], key: &SigningKey) -> Result<()> {
    let mut footer = footer_of(file)?;
    let signature: [u8; 64] = key
        .0
        .sign(&message(file))
        .as_ref()
        .try_into()
        .expect("an ed25519 signature has 64 bytes");
    footer.set_ed25519(&key.public_key(), &signature);
    let encoded = footer.encode().map_err(invalid)?;
    let start = file.len() - FOOTER_SIZE;
    file[start..].copy_from_slice(&encoded);
    Ok(())
}

/// What the signature of a file says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signature {
    Unsigned,
    /// signed, and the signature verifies with this key
    Valid(PublicKey),
}

/// Checks the signature of `file`, the bytes of an extension file: an error if it is of a scheme this PintailDB does
/// not know, or does not verify (the file was changed after it was signed). Whether the key is trusted is the
/// caller's question.
pub fn verify(file: &[u8]) -> std::result::Result<Signature, String> {
    let footer = Footer::decode(file)?;
    if footer.is_unsigned() {
        return Ok(Signature::Unsigned);
    }
    let Some((key, signature)) = footer.ed25519() else {
        return Err(format!(
            "it is signed with scheme {}, which this PintailDB does not know (it checks scheme {SCHEME_ED25519}, \
             ed25519)",
            footer.scheme()
        ));
    };
    // ring checks a signature against a key of small order without complaint, and for about one file in four an
    // all-zero signature verifies with such a key; no key that signs has small order
    if has_small_order(&key) {
        return Err(
            "its signature is not valid: its key is a point of small order, which no signing key is".to_string(),
        );
    }
    UnparsedPublicKey::new(&ED25519, key)
        .verify(&message(file), &signature)
        .map_err(|_| {
            "its signature does not match its contents: the file was changed after it was signed".to_string()
        })?;
    Ok(Signature::Valid(key))
}

/// The encodings of the points of small order of edwards25519, with the sign bit of x clear: the y coordinates 0,
/// 1, the two of order 8 and p - 1, and the non-canonical p and p + 1 (`ge25519_has_small_order` of libsodium).
const SMALL_ORDER: [[u8; 32]; 7] = {
    let mut points = [[0u8; 32]; 7];
    points[1][0] = 1;
    points[2] = [
        0x26, 0xe8, 0x95, 0x8f, 0xc2, 0xb2, 0x27, 0xb0, 0x45, 0xc3, 0xf4, 0x89, 0xf2, 0xef, 0x98, 0xf0, 0xd5, 0xdf,
        0xac, 0x05, 0xd3, 0xc6, 0x33, 0x39, 0xb1, 0x38, 0x02, 0x88, 0x6d, 0x53, 0xfc, 0x05,
    ];
    points[3] = [
        0xc7, 0x17, 0x6a, 0x70, 0x3d, 0x4d, 0xd8, 0x4f, 0xba, 0x3c, 0x0b, 0x76, 0x0d, 0x10, 0x67, 0x0f, 0x2a, 0x20,
        0x53, 0xfa, 0x2c, 0x39, 0xcc, 0xc6, 0x4e, 0xc7, 0xfd, 0x77, 0x92, 0xac, 0x03, 0x7a,
    ];
    // p - 1, p and p + 1, with p = 2^255 - 19
    let mut i = 4;
    while i < 7 {
        let mut point = [0xffu8; 32];
        point[0] = 0xec + (i - 4) as u8;
        point[31] = 0x7f;
        points[i] = point;
        i += 1;
    }
    points
};

/// Whether the public key `key` is a point of small order (whatever the sign bit of its x).
fn has_small_order(key: &PublicKey) -> bool {
    let mut y = *key;
    y[31] &= 0x7f;
    SMALL_ORDER.contains(&y)
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let word = chunk
            .iter()
            .enumerate()
            .fold(0u32, |word, (i, &b)| word | (u32::from(b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(BASE64[(word >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let text = text.trim_end_matches('=');
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut word, mut bits) = (0u32, 0);
    for c in text.bytes() {
        let value = BASE64.iter().position(|&b| b == c)? as u32;
        word = (word << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((word >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extension(name: &str) -> Vec<u8> {
        let mut file = b"the bytes of a library".to_vec();
        file.extend_from_slice(&Footer::new(name, "0.1.0").encode().unwrap());
        file
    }

    #[test]
    fn base64_round_trip() {
        for len in 0..10 {
            let bytes: Vec<u8> = (0..len).map(|i| (i * 37 + 5) as u8).collect();
            assert_eq!(base64_decode(&base64_encode(&bytes)).unwrap(), bytes);
        }
        assert_eq!(base64_encode(b"Man"), "TWFu");
        assert_eq!(base64_encode(b"Ma"), "TWE=");
        assert_eq!(base64_decode("TWE=").unwrap(), b"Ma");
        assert!(base64_decode("TW!=").is_none());
    }

    #[test]
    fn sign_and_verify() {
        let key = SigningKey::from_pem(&generate_key().unwrap()).unwrap();
        let mut file = extension("demo");
        assert_eq!(verify(&file), Ok(Signature::Unsigned));
        sign(&mut file, &key).unwrap();
        assert_eq!(verify(&file), Ok(Signature::Valid(key.public_key())));
        assert_eq!(Footer::decode(&file).unwrap().name, "demo");

        // a changed byte of the library, of the footer, or of the signature fails
        for at in [
            0,
            file.len() - FOOTER_SIZE + 8,
            file.len() - FOOTER_SIZE + SIGNATURE_OFFSET + 40,
        ] {
            let mut changed = file.clone();
            changed[at] ^= 1;
            assert!(
                verify(&changed).unwrap_err().contains("changed after it was signed"),
                "byte {at}"
            );
        }
        // signing again with another key replaces the signature
        let other = SigningKey::from_pem(&generate_key().unwrap()).unwrap();
        sign(&mut file, &other).unwrap();
        assert_eq!(verify(&file), Ok(Signature::Valid(other.public_key())));
    }

    #[test]
    fn unknown_scheme() {
        let mut file = extension("demo");
        let at = file.len() - FOOTER_SIZE + SIGNATURE_OFFSET;
        file[at] = 9;
        assert!(verify(&file).unwrap_err().contains("scheme 9"));
    }

    /// The file `extension` with the ed25519 `key` and `signature` in its slot.
    fn with_slot(key: &PublicKey, signature: &[u8; 64], library: u32) -> Vec<u8> {
        let mut file = format!("the bytes of library {library}").into_bytes();
        let mut footer = Footer::new("demo", "0.1.0");
        footer.set_ed25519(key, signature);
        file.extend_from_slice(&footer.encode().unwrap());
        file
    }

    /// A slot of scheme ed25519 and nothing else, a corrupt signature, is refused for every file: its key, all zero,
    /// has small order, and ring would take its signature for about one file in four.
    #[test]
    fn small_order_keys() {
        for library in 0..64 {
            let file = with_slot(&[0; 32], &[0; 64], library);
            assert!(verify(&file).unwrap_err().contains("small order"), "library {library}");
        }
        // each point of the list, with either sign, has small order and is taken by ring: with the identity as R and
        // S zero, a signature verifies when the hash times the key is the identity, which then happens for some file
        let mut identity = [0u8; 64];
        identity[0] = 1;
        for point in SMALL_ORDER {
            for key in [point, {
                let mut negated = point;
                negated[31] |= 0x80;
                negated
            }] {
                assert!(has_small_order(&key));
                let verified = (0..64).any(|library| {
                    UnparsedPublicKey::new(&ED25519, key)
                        .verify(&message(&with_slot(&key, &identity, library)), &identity)
                        .is_ok()
                });
                assert!(verified, "{}", key_to_text(&key));
            }
        }
        // a real key does not have small order
        let key = SigningKey::from_pem(&generate_key().unwrap()).unwrap().public_key();
        assert!(!has_small_order(&key));
    }

    #[test]
    fn keys_as_text() {
        let key = SigningKey::from_pem(&generate_key().unwrap()).unwrap().public_key();
        let text = key_to_text(&key);
        assert_eq!(text.len(), 64);
        assert_eq!(parse_public_key(&text).unwrap(), key);
        assert_eq!(parse_public_key(&text.to_uppercase()).unwrap(), key);
        assert!(parse_public_key("abc").is_err());
        assert!(parse_public_key(&"g".repeat(64)).is_err());
        assert!(SigningKey::from_pem("not a key").is_err());
    }

    #[test]
    fn openssl_key() {
        // a throwaway key of `openssl genpkey -algorithm ed25519`: PKCS#8 v1, with no public key in it
        let pem = "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEIPWpSvDz5oBDTM/sJOTeWDYBZHLPLBsQeS7i4JFNFp1p\n-----END PRIVATE KEY-----\n";
        let key = SigningKey::from_pem(pem).unwrap();
        let mut file = extension("demo");
        sign(&mut file, &key).unwrap();
        assert_eq!(verify(&file), Ok(Signature::Valid(key.public_key())));
    }
}
