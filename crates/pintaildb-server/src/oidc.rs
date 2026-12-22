//! Token logins (`[oidc]`): a client logs in with a JWT its identity provider signed, an ID or access token, instead
//! of a password. The server checks the token's signature with the provider's public keys (a JWKS file, `jwks_path`),
//! its issuer, its audience and its expiry, and takes the user's name from one of its claims (`user_claim`). The user
//! must still be one of `[[users]]`, whose `databases` say what it may open.
//!
//! Only asymmetric signatures are taken: RS256, RS384, RS512, ES256 and ES384, checked with `ring`. `none` and the
//! HMAC algorithms are refused, so a public key can't be used as a shared secret.
//!
//! The keys are a JWKS document: a file (`jwks_path`), or the provider's `jwks_uri`, fetched over HTTPS by a task of
//! the server's ([`Verifier::refresh`]) when it starts serving and every `jwks_refresh_secs`, so a login never waits
//! on the provider. A token whose key id the keys don't have makes the server read the file again, or fetch the
//! keys again, at most once every [`RELOAD_EVERY`], so a provider's new key is taken without a restart; a login with
//! such a token waits for that fetch, at most [`KEY_WAIT`] ([`Verifier::identity_waiting`]), so the first tokens of a
//! new key log in too (Keycloak signs with a new key as soon as it is made). Until the
//! first fetch, and while the provider can't be reached, the keys last fetched are used: none at first, so token
//! logins fail until then.

use crate::config::Oidc;
use crate::lock;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::signature::{self, RsaPublicKeyComponents, UnparsedPublicKey, VerificationAlgorithm};
use serde::Deserialize;
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

/// How long one fetch of `jwks_uri` may take, from connecting to its last byte.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// The largest JWKS document taken from `jwks_uri`.
const MAX_JWKS_BYTES: usize = 1 << 20;

/// How often a token with an unknown key id may make the server read the JWKS file, or fetch the keys, again.
const RELOAD_EVERY: Duration = Duration::from_secs(10);

/// How long a login with a token of a key id the fetched keys lack waits for the keys to be fetched again: a fetch is
/// due at most [`RELOAD_EVERY`] after the last, and takes a moment.
const KEY_WAIT: Duration = Duration::from_secs(15);

pub(crate) struct Verifier {
    config: Oidc,
    keys: Mutex<Keys>,
    /// the TLS of `jwks_uri`, when the keys come from it
    fetching: Option<Arc<ClientConfig>>,
    /// wakes [`Verifier::refresh`] for a key id the keys lack
    wake: tokio::sync::Notify,
    /// wakes the logins waiting for keys ([`Verifier::identity_waiting`]) when [`Verifier::refresh`] fetched them
    fetched: tokio::sync::Notify,
}

impl std::fmt::Debug for Verifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Verifier")
            .field("issuer", &self.config.issuer)
            .finish_non_exhaustive()
    }
}

struct Keys {
    keys: Vec<Key>,
    read: Instant,
}

/// A public key of the JWKS file.
#[derive(Clone, Debug)]
struct Key {
    id: Option<String>,
    /// the algorithm the key is for, if the file says
    algorithm: Option<String>,
    material: Material,
}

#[derive(Clone, Debug)]
enum Material {
    Rsa {
        n: Vec<u8>,
        e: Vec<u8>,
    },
    /// an uncompressed point (`04 || x || y`) on `curve`
    Ec {
        curve: String,
        point: Vec<u8>,
    },
}

/// A JWK as JSON: only the members the server reads.
#[derive(Deserialize)]
struct Jwk {
    kty: String,
    kid: Option<String>,
    alg: Option<String>,
    #[serde(rename = "use")]
    usage: Option<String>,
    n: Option<String>,
    e: Option<String>,
    crv: Option<String>,
    x: Option<String>,
    y: Option<String>,
}

#[derive(Deserialize)]
struct JwkSet {
    keys: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct Header {
    alg: String,
    kid: Option<String>,
}

/// Reads the keys of a JWKS document: those for signatures that the server can check. Others (encryption keys,
/// symmetric keys, other curves) are left out.
fn parse_keys(text: &str) -> Result<Vec<Key>, String> {
    let set: JwkSet = serde_json::from_str(text).map_err(|error| format!("not a JWKS document: {error}"))?;
    let decode = |field: &Option<String>| field.as_deref().and_then(|text| URL_SAFE_NO_PAD.decode(text).ok());
    let mut keys = Vec::new();
    for value in set.keys {
        let Ok(jwk) = serde_json::from_value::<Jwk>(value) else {
            continue;
        };
        if jwk.usage.as_deref().is_some_and(|usage| usage != "sig") {
            continue;
        }
        let material = match jwk.kty.as_str() {
            "RSA" => match (decode(&jwk.n), decode(&jwk.e)) {
                (Some(n), Some(e)) => Material::Rsa { n, e },
                _ => continue,
            },
            "EC" => match (jwk.crv.as_deref(), decode(&jwk.x), decode(&jwk.y)) {
                (Some(curve @ ("P-256" | "P-384")), Some(x), Some(y)) => {
                    let mut point = vec![0x04];
                    point.extend(x);
                    point.extend(y);
                    Material::Ec {
                        curve: curve.to_string(),
                        point,
                    }
                }
                _ => continue,
            },
            _ => continue,
        };
        keys.push(Key {
            id: jwk.kid,
            algorithm: jwk.alg,
            material,
        });
    }
    Ok(keys)
}

/// The keys of a JWKS document from `source` (a file or URL, for errors); at least one.
fn usable_keys(text: &str, source: &str) -> Result<Vec<Key>, String> {
    let keys = parse_keys(text).map_err(|error| format!("{source}: {error}"))?;
    if keys.is_empty() {
        return Err(format!("{source}: no RSA or P-256/P-384 signing key in it"));
    }
    Ok(keys)
}

fn read_keys(path: &Path) -> Result<Vec<Key>, String> {
    let source = format!("oidc.jwks_path {}", path.display());
    let text = std::fs::read_to_string(path).map_err(|error| format!("{source}: {error}"))?;
    usable_keys(&text, &source)
}

/// The TLS a fetch of `jwks_uri` checks its server with: the CA certificates of `ca_path`, or the Mozilla roots.
fn client_tls(ca_path: Option<&Path>) -> Result<Arc<ClientConfig>, String> {
    use rustls_pki_types::CertificateDer;
    use rustls_pki_types::pem::PemObject;
    let mut roots = RootCertStore::empty();
    match ca_path {
        Some(path) => {
            let certificates = CertificateDer::pem_file_iter(path)
                .and_then(|certificates| certificates.collect::<Result<Vec<_>, _>>())
                .map_err(|error| format!("oidc.jwks_ca_path {}: {error}", path.display()))?;
            let (added, _) = roots.add_parsable_certificates(certificates);
            if added == 0 {
                return Err(format!("oidc.jwks_ca_path {}: no CA certificate in it", path.display()));
            }
        }
        None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
    }
    #[allow(
        deprecated,
        reason = "ring is the provider the build has; rustls advises against it for lack of post-quantum keys"
    )]
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// The body of a GET of `uri` (`https://` only), over HTTP/1.1.
async fn fetch(uri: &str, tls: Arc<ClientConfig>) -> Result<String, String> {
    use http_body_util::BodyExt;
    let parsed: hyper::Uri = uri.parse().map_err(|error| format!("not a URL: {error}"))?;
    if parsed.scheme_str() != Some("https") {
        return Err("not an https:// URL".into());
    }
    let host = parsed
        .host()
        .ok_or("no host")?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let port = parsed.port_u16().unwrap_or(443);
    let authority = parsed.authority().ok_or("no host")?.to_string();
    let tcp = tokio::net::TcpStream::connect((host.as_str(), port))
        .await
        .map_err(|error| format!("connecting: {error}"))?;
    let name = rustls_pki_types::ServerName::try_from(host).map_err(|error| error.to_string())?;
    let stream = tokio_rustls::TlsConnector::from(tls)
        .connect(name, tcp)
        .await
        .map_err(|error| format!("TLS: {error}"))?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
        .await
        .map_err(|error| format!("HTTP: {error}"))?;
    tokio::spawn(connection);
    let path = parsed.path_and_query().map_or("/", |path| path.as_str());
    let request = hyper::Request::get(path)
        .header(hyper::header::HOST, authority)
        .header(hyper::header::ACCEPT, "application/json")
        .header(
            hyper::header::USER_AGENT,
            concat!("pintaildb-server/", env!("CARGO_PKG_VERSION")),
        )
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .map_err(|error| error.to_string())?;
    let response = sender
        .send_request(request)
        .await
        .map_err(|error| format!("HTTP: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("HTTP status {}", response.status()));
    }
    let body = http_body_util::Limited::new(response.into_body(), MAX_JWKS_BYTES)
        .collect()
        .await
        .map_err(|error| format!("reading the body: {error}"))?
        .to_bytes();
    String::from_utf8(body.to_vec()).map_err(|_| "the body is not UTF-8".to_string())
}

/// The algorithm `ring` checks a signature of JWT algorithm `alg` with, made with `material`.
fn algorithm(alg: &str, material: &Material) -> Option<&'static dyn VerificationAlgorithm> {
    Some(match (alg, material) {
        ("RS256", Material::Rsa { .. }) => &signature::RSA_PKCS1_2048_8192_SHA256,
        ("RS384", Material::Rsa { .. }) => &signature::RSA_PKCS1_2048_8192_SHA384,
        ("RS512", Material::Rsa { .. }) => &signature::RSA_PKCS1_2048_8192_SHA512,
        ("ES256", Material::Ec { curve, .. }) if curve == "P-256" => &signature::ECDSA_P256_SHA256_FIXED,
        ("ES384", Material::Ec { curve, .. }) if curve == "P-384" => &signature::ECDSA_P384_SHA384_FIXED,
        _ => return None,
    })
}

impl Key {
    fn verifies(&self, alg: &str, message: &[u8], signature: &[u8]) -> bool {
        if self.algorithm.as_deref().is_some_and(|own| own != alg) {
            return false;
        }
        let Some(algorithm) = algorithm(alg, &self.material) else {
            return false;
        };
        match &self.material {
            Material::Rsa { n, e } => {
                let Some(parameters) = rsa_parameters(alg) else {
                    return false;
                };
                RsaPublicKeyComponents { n, e }
                    .verify(parameters, message, signature)
                    .is_ok()
            }
            Material::Ec { point, .. } => UnparsedPublicKey::new(algorithm, point)
                .verify(message, signature)
                .is_ok(),
        }
    }
}

fn rsa_parameters(alg: &str) -> Option<&'static signature::RsaParameters> {
    Some(match alg {
        "RS256" => &signature::RSA_PKCS1_2048_8192_SHA256,
        "RS384" => &signature::RSA_PKCS1_2048_8192_SHA384,
        "RS512" => &signature::RSA_PKCS1_2048_8192_SHA512,
        _ => return None,
    })
}

/// Whether `text` looks like a JWT (three base64url parts), not a session token of the server's (hex).
pub(crate) fn looks_like_jwt(text: &str) -> bool {
    text.split('.').count() == 3
}

impl Verifier {
    /// The verifier of `config`, with the keys of its JWKS file; fails when the file can't be read or has no key.
    /// The keys of a `jwks_uri` come when [`Verifier::refresh`] runs.
    pub(crate) fn new(config: &Oidc) -> Result<Self, String> {
        let (keys, fetching) = match (&config.jwks_path, &config.jwks_uri) {
            (Some(path), _) => (read_keys(path)?, None),
            (None, Some(_)) => (Vec::new(), Some(client_tls(config.jwks_ca_path.as_deref())?)),
            (None, None) => return Err("[oidc] takes one of jwks_path and jwks_uri".into()),
        };
        Ok(Verifier {
            config: config.clone(),
            keys: Mutex::new(Keys {
                keys,
                read: Instant::now(),
            }),
            fetching,
            wake: tokio::sync::Notify::new(),
            fetched: tokio::sync::Notify::new(),
        })
    }

    /// Fetches the keys of `jwks_uri` now, then every `jwks_refresh_secs`, and when a token names a key id they
    /// lack (at most every [`RELOAD_EVERY`]); ends when the verifier is dropped. Does nothing for a `jwks_path`.
    pub(crate) async fn refresh(verifier: Weak<Verifier>) {
        loop {
            let Some(this) = verifier.upgrade() else {
                return;
            };
            let (Some(tls), Some(uri)) = (this.fetching.clone(), this.config.jwks_uri.clone()) else {
                return;
            };
            let fetched = match tokio::time::timeout(FETCH_TIMEOUT, fetch(&uri, tls)).await {
                Ok(Ok(text)) => usable_keys(&text, &format!("oidc.jwks_uri {uri}")),
                Ok(Err(error)) => Err(format!("oidc.jwks_uri {uri}: {error}")),
                Err(_) => Err(format!(
                    "oidc.jwks_uri {uri}: no answer in {} s",
                    FETCH_TIMEOUT.as_secs()
                )),
            };
            match fetched {
                Ok(keys) => {
                    tracing::info!(target: "pintaildb_server::login", keys = keys.len(), %uri, "JWKS fetched");
                    let mut held = lock(&this.keys);
                    held.keys = keys;
                    held.read = Instant::now();
                    drop(held);
                    this.fetched.notify_waiters();
                }
                // the keys fetched last are kept
                Err(error) => tracing::warn!(target: "pintaildb_server::login", %error, "JWKS not fetched"),
            }
            // the next fetch: after jwks_refresh_secs, or when a token names a key id the keys lack, but no sooner
            // than RELOAD_EVERY after this one. A server dropped meanwhile ends the task when the wait ends.
            let fetched_at = tokio::time::Instant::now();
            let every = Duration::from_secs(this.config.jwks_refresh_secs);
            tokio::select! {
                _ = tokio::time::sleep(every) => {}
                _ = this.wake.notified() => tokio::time::sleep_until(fetched_at + RELOAD_EVERY).await,
            }
        }
    }

    /// The user a token logs in, or why it doesn't: a bad signature, another issuer or audience, an expired token.
    pub(crate) fn user(&self, token: &str) -> Result<String, String> {
        self.identity(token).map(|identity| identity.name)
    }

    /// As [`Verifier::identity`], but a token of a key id the keys of `jwks_uri` lack waits, at most [`KEY_WAIT`], for
    /// the keys to be fetched again (which its first check asked for), and is checked again each time they are.
    pub(crate) async fn identity_waiting(&self, token: &str) -> Result<Identity, String> {
        let deadline = tokio::time::Instant::now() + KEY_WAIT;
        loop {
            // waiting starts before the check, so a fetch that ends between the two still wakes it
            let fetched = self.fetched.notified();
            tokio::pin!(fetched);
            fetched.as_mut().enable();
            let result = self.identity(token);
            if result.is_ok() || self.fetching.is_none() || !self.lacks_key_of(token) {
                return result;
            }
            if tokio::time::timeout_at(deadline, fetched).await.is_err() {
                return result;
            }
        }
    }

    /// Whether `token` names a key id the keys lack.
    fn lacks_key_of(&self, token: &str) -> bool {
        let header = token
            .split('.')
            .next()
            .and_then(|part| URL_SAFE_NO_PAD.decode(part).ok())
            .and_then(|bytes| serde_json::from_slice::<Header>(&bytes).ok());
        match header.and_then(|header| header.kid) {
            Some(kid) => !lock(&self.keys)
                .keys
                .iter()
                .any(|key| key.id.as_deref() == Some(kid.as_str())),
            None => false,
        }
    }

    /// The user a token logs in, and the databases its `databases_claim` lists, or why it doesn't log in.
    pub(crate) fn identity(&self, token: &str) -> Result<Identity, String> {
        self.user_at(token, SystemTime::now())
    }

    fn user_at(&self, token: &str, now: SystemTime) -> Result<Identity, String> {
        let mut parts = token.split('.');
        let (Some(header), Some(payload), Some(signature), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err("not a JWT".into());
        };
        let decode = |part: &str, what: &str| {
            URL_SAFE_NO_PAD
                .decode(part)
                .map_err(|_| format!("the token's {what} is not base64url"))
        };
        let header: Header = serde_json::from_slice(&decode(header, "header")?)
            .map_err(|_| "the token's header is not a JWT header".to_string())?;
        let signature = decode(signature, "signature")?;
        if !matches!(header.alg.as_str(), "RS256" | "RS384" | "RS512" | "ES256" | "ES384") {
            return Err(format!("the token is signed with {}, which is not taken", header.alg));
        }
        let message = &token.as_bytes()[..token.rfind('.').expect("three parts")];
        if !self.signature_verifies(&header, message, &signature) {
            return Err("the token's signature is not one of the provider's keys".into());
        }
        let claims: serde_json::Value = serde_json::from_slice(&decode(payload, "claims")?)
            .map_err(|_| "the token's claims are not JSON".to_string())?;
        self.check_claims(&claims, now)
    }

    /// Whether one of the keys verifies the signature; reads the keys again for a key id it doesn't know.
    fn signature_verifies(&self, header: &Header, message: &[u8], signature: &[u8]) -> bool {
        let matching = |keys: &[Key]| -> Vec<Key> {
            keys.iter()
                .filter(|key| header.kid.is_none() || key.id == header.kid)
                .cloned()
                .collect()
        };
        let mut candidates = matching(&lock(&self.keys).keys);
        if candidates.is_empty() && header.kid.is_some() {
            let mut keys = lock(&self.keys);
            match &self.config.jwks_path {
                Some(path) if keys.read.elapsed() >= RELOAD_EVERY => {
                    keys.read = Instant::now();
                    match read_keys(path) {
                        Ok(read) => keys.keys = read,
                        Err(error) => tracing::warn!(target: "pintaildb_server::login", %error, "JWKS not read again"),
                    }
                }
                Some(_) => {}
                // fetched by the refresh task: this login fails, a later one may find the key
                None => self.wake.notify_one(),
            }
            candidates = matching(&keys.keys);
        }
        candidates
            .iter()
            .any(|key| key.verifies(&header.alg, message, signature))
    }

    fn check_claims(&self, claims: &serde_json::Value, now: SystemTime) -> Result<Identity, String> {
        let config = &self.config;
        if claims["iss"].as_str() != Some(config.issuer.as_str()) {
            return Err(format!("the token's issuer is not {:?}", config.issuer));
        }
        let audience_is_ours = match &claims["aud"] {
            serde_json::Value::String(audience) => *audience == config.audience,
            serde_json::Value::Array(audiences) => audiences.iter().any(|audience| *audience == *config.audience),
            _ => false,
        };
        if !audience_is_ours {
            return Err(format!("the token is not for audience {:?}", config.audience));
        }
        let now = now.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs());
        let Some(expires) = claims["exp"].as_u64() else {
            return Err("the token has no expiry (exp)".into());
        };
        if now > expires.saturating_add(config.leeway_secs) {
            return Err("the token has expired".into());
        }
        if let Some(not_before) = claims["nbf"].as_u64()
            && now.saturating_add(config.leeway_secs) < not_before
        {
            return Err("the token is not valid yet (nbf)".into());
        }
        let name = match claims[config.user_claim.as_str()].as_str() {
            Some(user) if !user.is_empty() => user.to_string(),
            _ => {
                return Err(format!(
                    "the token has no {:?} claim to name its user",
                    config.user_claim
                ));
            }
        };
        let databases = config
            .databases_claim
            .as_deref()
            .and_then(|claim| databases_of(&claims[claim]));
        Ok(Identity {
            name,
            databases,
            expires: expires.saturating_add(config.leeway_secs),
        })
    }
}

/// The time now, in seconds since the Unix epoch.
pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Who a token logs in: its user, and the databases its `databases_claim` lists, if the server has one and the token
/// has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Identity {
    pub(crate) name: String,
    pub(crate) databases: Option<Vec<String>>,
    /// when the token stops being taken: its `exp` plus `leeway_secs`, in seconds since the Unix epoch
    pub(crate) expires: u64,
}

/// The database names of a claim: a JSON array of strings, or a string of names apart by spaces or commas. `"*"`
/// (every database) is not taken from a token, nor a name that is not a database's.
fn databases_of(claim: &serde_json::Value) -> Option<Vec<String>> {
    let names: Vec<&str> = match claim {
        serde_json::Value::Array(items) => items.iter().filter_map(serde_json::Value::as_str).collect(),
        serde_json::Value::String(text) => text.split([' ', ',']).collect(),
        _ => return None,
    };
    Some(
        names
            .into_iter()
            .map(str::trim)
            .filter(|name| crate::config::valid_database_name(name))
            .map(str::to_string)
            .collect(),
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};

    /// An ES256 key, and its JWKS document with key id `kid`.
    pub(crate) fn es256_key(kid: &str) -> (EcdsaKeyPair, String) {
        let random = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &random).unwrap();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &random).unwrap();
        let point = pair.public_key().as_ref();
        let jwks = serde_json::json!({"keys": [{
            "kty": "EC", "crv": "P-256", "kid": kid, "use": "sig", "alg": "ES256",
            "x": URL_SAFE_NO_PAD.encode(&point[1..33]), "y": URL_SAFE_NO_PAD.encode(&point[33..65]),
        }]});
        (pair, jwks.to_string())
    }

    /// A JWT of `claims` signed by `key` with key id `kid`.
    pub(crate) fn sign(key: &EcdsaKeyPair, kid: &str, claims: &serde_json::Value) -> String {
        let header = serde_json::json!({"alg": "ES256", "typ": "JWT", "kid": kid});
        let message = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header.to_string()),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let signature = key.sign(&SystemRandom::new(), message.as_bytes()).unwrap();
        format!("{message}.{}", URL_SAFE_NO_PAD.encode(signature.as_ref()))
    }

    fn now() -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
    }

    fn verifier(jwks: &str) -> (Verifier, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "pintail-jwks-{}-{}.json",
            std::process::id(),
            now() as u128 * 1000 + u128::from(rand_suffix())
        ));
        std::fs::write(&path, jwks).unwrap();
        let config = Oidc {
            issuer: "https://id.example".into(),
            audience: "pintaildb".into(),
            jwks_path: Some(path.clone()),
            jwks_uri: None,
            jwks_ca_path: None,
            jwks_refresh_secs: 300,
            user_claim: "email".into(),
            leeway_secs: 30,
            databases_claim: None,
            postgres_auth: Default::default(),
            scope: "openid".into(),
        };
        (Verifier::new(&config).unwrap(), path)
    }

    fn rand_suffix() -> u16 {
        let mut bytes = [0u8; 2];
        ring::rand::SecureRandom::fill(&SystemRandom::new(), &mut bytes).unwrap();
        u16::from_le_bytes(bytes)
    }

    fn claims() -> serde_json::Value {
        serde_json::json!({"iss": "https://id.example", "aud": ["other", "pintaildb"], "exp": now() + 300,
                           "email": "alice@example.com"})
    }

    #[test]
    fn a_signed_token_names_its_user() {
        let (key, jwks) = es256_key("k1");
        let (verifier, path) = verifier(&jwks);
        assert_eq!(
            verifier.user(&sign(&key, "k1", &claims())).unwrap(),
            "alice@example.com"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn wrong_tokens_are_refused_with_why() {
        let (key, jwks) = es256_key("k1");
        let (other, _) = es256_key("k1");
        let (verifier, path) = verifier(&jwks);
        let with = |change: &dyn Fn(&mut serde_json::Value)| {
            let mut claims = claims();
            change(&mut claims);
            verifier.user(&sign(&key, "k1", &claims)).unwrap_err()
        };
        assert!(with(&|c| c["iss"] = "https://evil.example".into()).contains("issuer"));
        assert!(with(&|c| c["aud"] = "other".into()).contains("audience"));
        assert!(with(&|c| c["exp"] = (now() - 60).into()).contains("expired"));
        assert!(with(&|c| c["nbf"] = (now() + 600).into()).contains("not valid yet"));
        assert!(with(&|c| drop(c.as_object_mut().unwrap().remove("exp"))).contains("no expiry"));
        assert!(with(&|c| drop(c.as_object_mut().unwrap().remove("email"))).contains("email"));
        // within the leeway, an expired token is still taken
        let mut claims = claims();
        claims["exp"] = (now() - 10).into();
        verifier.user(&sign(&key, "k1", &claims)).unwrap();

        // another key's signature, a token changed after signing, and unsigned or HMAC tokens
        assert!(
            verifier
                .user(&sign(&other, "k1", &self::claims()))
                .unwrap_err()
                .contains("signature")
        );
        let token = sign(&key, "k1", &self::claims());
        let mut parts: Vec<&str> = token.split('.').collect();
        let mut forged = self::claims();
        forged["email"] = "admin@example.com".into();
        let forged = URL_SAFE_NO_PAD.encode(forged.to_string());
        parts[1] = &forged;
        assert!(verifier.user(&parts.join(".")).unwrap_err().contains("signature"));
        for alg in ["none", "HS256"] {
            let header = URL_SAFE_NO_PAD.encode(format!(r#"{{"alg":"{alg}"}}"#));
            let token = format!("{header}.{}.", URL_SAFE_NO_PAD.encode(self::claims().to_string()));
            assert!(verifier.user(&token).unwrap_err().contains("not taken"), "{alg}");
        }
        assert!(verifier.user("abc").unwrap_err().contains("not a JWT"));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_new_key_id_reads_the_keys_again() {
        let (old, jwks) = es256_key("old");
        let (verifier, path) = verifier(&jwks);
        let (new, new_jwks) = es256_key("new");
        std::fs::write(&path, new_jwks).unwrap();
        // read under RELOAD_EVERY ago: not read again yet
        assert!(verifier.user(&sign(&new, "new", &claims())).is_err());
        lock(&verifier.keys).read = Instant::now() - RELOAD_EVERY;
        assert_eq!(
            verifier.user(&sign(&new, "new", &claims())).unwrap(),
            "alice@example.com"
        );
        assert!(
            verifier.user(&sign(&old, "old", &claims())).is_err(),
            "the old key is gone"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn rsa_keys_verify_rs256() {
        // RFC 7515 appendix A.2: an RS256 JWS and its key (the example's claims are not checked here)
        let jwks = r#"{"keys":[{"kty":"RSA",
            "n":"ofgWCuLjybRlzo0tZWJjNiuSfb4p4fAkd_wWJcyQoTbji9k0l8W26mPddxHmfHQp-Vaw-4qPCJrcS2mJPMEzP1Pt0Bm4d4QlL-yRT-SFd2lZS-pCgNMsD1W_YpRPEwOWvG6b32690r2jZ47soMZo9wGzjb_7OMg0LOL-bSf63kpaSHSXndS5z5rexMdbBYUsLA9e-KXBdQOS-UTo7WTBEMa2R2CapHg665xsmtdVMTBQY4uDZlxvb3qCo5ZwKh9kG4LT6_I5IhlJH7aGhyxXFvUK-DWNmoudF8NAco9_h9iaGNj8q2ethFkMLs91kzk2PAcDTW9gb54h4FRWyuXpoQ",
            "e":"AQAB"}]}"#;
        let token = "eyJhbGciOiJSUzI1NiJ9.eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ.cC4hiUPoj9Eetdgtv3hF80EGrhuB__dzERat0XF9g2VtQgr9PJbu3XOiZj5RZmh7AAuHIm4Bh-0Qc_lF5YKt_O8W2Fp5jujGbds9uJdbF9CUAr7t1dnZcAcQjbKBYNX4BAynRFdiuB--f_nZLgrnbyTyWzO75vRK5h6xBArLIARNPvkSjtQBMHlb1L07Qe7K0GarZRmB_eSN9383LcOLn6_dO--xi12jzDwusC-eOkHWEsqtFZESc6BfI7noOPqvhJ1phCnvWh6IeYI2w9QOYEUipUTI8np6LbgGY9Fs98rqVt5AXLIhWkWywlVmtVrBp0igcN_IoypGlUPQGe77Rw";
        let keys = parse_keys(jwks).unwrap();
        let message = &token.as_bytes()[..token.rfind('.').unwrap()];
        let signature = URL_SAFE_NO_PAD.decode(token.rsplit('.').next().unwrap()).unwrap();
        assert!(keys[0].verifies("RS256", message, &signature));
        assert!(!keys[0].verifies("RS256", b"something else", &signature));
        assert!(!keys[0].verifies("ES256", message, &signature));
    }

    #[test]
    fn the_databases_claim_lists_names_as_an_array_or_a_string() {
        use serde_json::json;
        let names = |claim: serde_json::Value| databases_of(&claim);
        assert_eq!(names(json!(["hr", "sales"])), Some(vec!["hr".into(), "sales".into()]));
        assert_eq!(names(json!("hr sales")), Some(vec!["hr".into(), "sales".into()]));
        assert_eq!(names(json!("hr, sales")), Some(vec!["hr".into(), "sales".into()]));
        // every database, or names that are not a database's, are not taken from a token
        assert_eq!(names(json!(["*", "../etc", "hr"])), Some(vec!["hr".into()]));
        assert_eq!(names(json!(5)), None);
        assert_eq!(names(serde_json::Value::Null), None);
    }
}
