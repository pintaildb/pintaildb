// Ported from azure-ext/src/azure_storage_account_client.cpp (`CreateChainedTokenCredential`,
// `CreateClientCredential`, `AccessTokenCredential`, `GetManagedIdentityCredential`), with the token requests of the
// Azure SDK's identity credentials it uses (`ClientSecretCredential`, `ClientCertificateCredential`,
// `ManagedIdentityCredential`, `WorkloadIdentityCredential`, `EnvironmentCredential`, `AzureCliCredential`,
// `DefaultAzureCredential`, `ChainedTokenCredential`) written out against Microsoft Entra ID's documented endpoints
// @ rust-port-baseline
//
//! What a request is signed with: an account key (Shared Key), a SAS token, a bearer token for
//! `https://storage.azure.com`, or nothing. Tokens come from a [`TokenSource`] and are kept, by the source's
//! description, until five minutes before they expire, across queries.

use base64::Engine;
use parking_lot::Mutex;
use pintaildb_httpfs::client::{self, HttpParams, Method};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The scope (resource) tokens are asked for.
const STORAGE_RESOURCE: &str = "https://storage.azure.com";
/// `AZURE_AUTHORITY_HOST`'s default.
const DEFAULT_AUTHORITY: &str = "https://login.microsoftonline.com";
/// The instance metadata endpoint (IMDS) of an Azure machine.
const IMDS_ENDPOINT: &str = "http://169.254.169.254/metadata/identity/oauth2/token";

/// What a request is signed with.
#[derive(Clone)]
pub enum Credential {
    Anonymous,
    /// an account key, decoded
    SharedKey {
        account: String,
        key: Vec<u8>,
    },
    /// a SAS token: the query it adds
    Sas(String),
    Token(Arc<CachedToken>),
}

/// Whether requests are signed the same: a token is the same where its source is (`CachedToken::shared`).
impl PartialEq for Credential {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Credential::Anonymous, Credential::Anonymous) => true,
            (
                Credential::SharedKey { account, key },
                Credential::SharedKey {
                    account: other_account,
                    key: other_key,
                },
            ) => account == other_account && key == other_key,
            (Credential::Sas(sas), Credential::Sas(other)) => sas == other,
            (Credential::Token(token), Credential::Token(other)) => Arc::ptr_eq(token, other),
            _ => false,
        }
    }
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Credential::Anonymous => f.write_str("Anonymous"),
            Credential::SharedKey { account, .. } => write!(f, "SharedKey({account})"),
            Credential::Sas(_) => f.write_str("Sas"),
            Credential::Token(token) => write!(f, "Token({})", token.source.name()),
        }
    }
}

/// A token and when it expires, in seconds since 1970.
#[derive(Debug, Clone)]
pub struct AccessToken {
    pub token: String,
    pub expires_on: u64,
}

/// `TokenCredential`: where tokens come from.
pub trait TokenSource: Send + Sync {
    /// The name its errors give (`GetCredentialName`).
    fn name(&self) -> &'static str;
    /// A new token, or why there is none.
    fn get_token(&self, params: &HttpParams) -> Result<AccessToken, String>;
}

/// A source and the token it gave last.
pub struct CachedToken {
    source: Box<dyn TokenSource>,
    token: Mutex<Option<AccessToken>>,
}

impl CachedToken {
    /// The token of `source`, shared by every credential with the same `key` (a description of the source, with
    /// its secrets hashed), so that a query does not ask for one again.
    pub fn shared(key: String, source: Box<dyn TokenSource>) -> Arc<CachedToken> {
        static CACHE: OnceLock<Mutex<HashMap<String, Arc<CachedToken>>>> = OnceLock::new();
        let mut cache = CACHE.get_or_init(Mutex::default).lock();
        cache
            .entry(key)
            .or_insert_with(|| {
                Arc::new(CachedToken {
                    source,
                    token: Mutex::new(None),
                })
            })
            .clone()
    }

    /// A token not about to expire: the one kept, or a new one.
    pub fn token(&self, params: &HttpParams) -> Result<String, String> {
        let mut kept = self.token.lock();
        if let Some(token) = &*kept
            && token.expires_on > now_seconds() + 300
        {
            return Ok(token.token.clone());
        }
        let token = self.source.get_token(params)?;
        let text = token.token.clone();
        *kept = Some(token);
        Ok(text)
    }
}

fn now_seconds() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// A description of a secret for a cache key: its SHA-256, so that the key holds no secret.
pub fn fingerprint(secret: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, secret.as_bytes());
    base64::engine::general_purpose::STANDARD_NO_PAD.encode(digest.as_ref())
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// Endpoints a test puts in place of Entra ID's and the managed identity's (setting the environment is not safe in
/// a test that runs threads).
#[cfg(any(test, feature = "test-server"))]
static TEST_ENDPOINTS: Mutex<Option<(String, String)>> = Mutex::new(None);

/// Sends token requests to `authority` (for Entra ID) and `managed_identity` (as App Service's endpoint) from now on.
#[cfg(any(test, feature = "test-server"))]
pub fn set_test_endpoints(authority: &str, managed_identity: &str) {
    *TEST_ENDPOINTS.lock() = Some((authority.to_string(), managed_identity.to_string()));
}

fn test_endpoints() -> Option<(String, String)> {
    #[cfg(any(test, feature = "test-server"))]
    return TEST_ENDPOINTS.lock().clone();
    #[cfg(not(any(test, feature = "test-server")))]
    None
}

/// `AZURE_AUTHORITY_HOST`, without its trailing `/`.
fn authority_host() -> String {
    test_endpoints()
        .map(|(authority, _)| authority)
        .or_else(|| env("AZURE_AUTHORITY_HOST"))
        .unwrap_or_else(|| DEFAULT_AUTHORITY.to_string())
        .trim_end_matches('/')
        .to_string()
}

/// The parameters of a token request: those of the storage requests, with fewer retries (the SDK's identity
/// clients fail fast, and a chain tries the next source). It is not logged, as in C++: only storage clients log.
fn token_params(params: &HttpParams) -> HttpParams {
    HttpParams {
        retries: params.retries.min(1),
        logger: client::Logger::default(),
        ..params.clone()
    }
}

/// A token response of Entra ID or a managed identity endpoint: `access_token` and `expires_in` (seconds from now)
/// or `expires_on` (seconds since 1970, a number or a string).
fn parse_token_response(source: &str, status: u16, body: &[u8]) -> Result<AccessToken, String> {
    let text = String::from_utf8_lossy(body);
    let json: serde_json::Value = serde_json::from_str(&text)
        .map_err(|_| format!("{source}: the token response is not JSON (HTTP {status}): {text}"))?;
    if !(200..300).contains(&status) {
        let description = json["error_description"]
            .as_str()
            .or_else(|| json["error"].as_str())
            .or_else(|| json["message"].as_str())
            .unwrap_or(&text);
        return Err(format!("{source} authentication failed (HTTP {status}): {description}"));
    }
    let token = json["access_token"]
        .as_str()
        .ok_or_else(|| format!("{source}: the token response has no access_token"))?;
    let number = |value: &serde_json::Value| value.as_u64().or_else(|| value.as_str().and_then(|s| s.parse().ok()));
    let expires_on = number(&json["expires_on"])
        .or_else(|| number(&json["expires_in"]).map(|seconds| now_seconds() + seconds))
        .unwrap_or_else(|| now_seconds() + 3600);
    Ok(AccessToken {
        token: token.to_string(),
        expires_on,
    })
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(name, value)| format!("{name}={}", crate::rest::encode_query(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// The client credentials grant of Entra ID (`ClientCredentialCore`): a secret or a signed assertion.
fn client_credentials_token(
    source: &str,
    tenant_id: &str,
    client_id: &str,
    secret: (&str, &str),
    params: &HttpParams,
) -> Result<AccessToken, String> {
    let url = format!("{}/{tenant_id}/oauth2/v2.0/token", authority_host());
    let scope = format!("{STORAGE_RESOURCE}/.default");
    let mut pairs = vec![
        ("grant_type", "client_credentials"),
        ("client_id", client_id),
        ("scope", scope.as_str()),
    ];
    if secret.0 == "client_assertion" {
        pairs.push((
            "client_assertion_type",
            "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
        ));
    }
    pairs.push(secret);
    let headers = [(
        "Content-Type".to_string(),
        "application/x-www-form-urlencoded".to_string(),
    )];
    let response = client::request_with_body(
        Method::Post,
        &url,
        &headers,
        bytes::Bytes::from(form(&pairs)),
        &token_params(params),
    )
    .map_err(|error| format!("{source}: could not reach {url}: {}", error.0))?;
    parse_token_response(source, response.status, &response.body)
}

/// `AccessTokenCredential`: a token given in the secret, never refreshed.
pub struct StaticToken(pub String);

impl TokenSource for StaticToken {
    fn name(&self) -> &'static str {
        "AccessTokenCredential"
    }

    fn get_token(&self, _params: &HttpParams) -> Result<AccessToken, String> {
        Ok(AccessToken {
            token: self.0.clone(),
            expires_on: u64::MAX,
        })
    }
}

/// `ClientSecretCredential`.
pub struct ClientSecret {
    pub tenant_id: String,
    pub client_id: String,
    pub client_secret: String,
}

impl TokenSource for ClientSecret {
    fn name(&self) -> &'static str {
        "ClientSecretCredential"
    }

    fn get_token(&self, params: &HttpParams) -> Result<AccessToken, String> {
        client_credentials_token(
            self.name(),
            &self.tenant_id,
            &self.client_id,
            ("client_secret", &self.client_secret),
            params,
        )
    }
}

/// `ClientCertificateCredential`: a PEM file with the certificate and its RSA key; each request is a JWT the key
/// signs (RS256), naming the certificate by its SHA-1 thumbprint (`x5t`).
pub struct ClientCertificate {
    pub tenant_id: String,
    pub client_id: String,
    pub certificate_path: String,
}

/// The DER of each PEM block of `label` in `text`.
fn pem_blocks(text: &str, label: &str) -> Vec<Vec<u8>> {
    let (begin, end) = (format!("-----BEGIN {label}-----"), format!("-----END {label}-----"));
    let mut blocks = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(&begin) {
        let after = &rest[start + begin.len()..];
        let Some(stop) = after.find(&end) else { break };
        let body: String = after[..stop].chars().filter(|c| !c.is_whitespace()).collect();
        if let Ok(der) = base64::engine::general_purpose::STANDARD.decode(body) {
            blocks.push(der);
        }
        rest = &after[stop + end.len()..];
    }
    blocks
}

impl ClientCertificate {
    fn assertion(&self, audience: &str) -> Result<String, String> {
        let name = self.name();
        let text = std::fs::read_to_string(&self.certificate_path)
            .map_err(|error| format!("{name}: could not read '{}': {error}", self.certificate_path))?;
        let certificate = pem_blocks(&text, "CERTIFICATE")
            .into_iter()
            .next()
            .ok_or_else(|| format!("{name}: '{}' has no certificate", self.certificate_path))?;
        let key = pem_blocks(&text, "PRIVATE KEY")
            .into_iter()
            .find_map(|der| ring::signature::RsaKeyPair::from_pkcs8(&der).ok())
            .or_else(|| {
                pem_blocks(&text, "RSA PRIVATE KEY")
                    .into_iter()
                    .find_map(|der| ring::signature::RsaKeyPair::from_der(&der).ok())
            })
            .ok_or_else(|| format!("{name}: '{}' has no RSA private key", self.certificate_path))?;
        let url64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let thumbprint = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &certificate);
        let header = serde_json::json!({"alg": "RS256", "typ": "JWT", "x5t": url64.encode(thumbprint.as_ref())});
        let now = now_seconds();
        let mut id = [0u8; 16];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut id)
            .map_err(|_| format!("{name}: no random numbers"))?;
        let claims = serde_json::json!({
            "aud": audience, "iss": self.client_id, "sub": self.client_id,
            "jti": url64.encode(id), "nbf": now, "exp": now + 600,
        });
        let signing_input = format!(
            "{}.{}",
            url64.encode(header.to_string()),
            url64.encode(claims.to_string())
        );
        let mut signature = vec![0; key.public().modulus_len()];
        key.sign(
            &ring::signature::RSA_PKCS1_SHA256,
            &ring::rand::SystemRandom::new(),
            signing_input.as_bytes(),
            &mut signature,
        )
        .map_err(|_| format!("{name}: could not sign with the key of '{}'", self.certificate_path))?;
        Ok(format!("{signing_input}.{}", url64.encode(signature)))
    }
}

impl TokenSource for ClientCertificate {
    fn name(&self) -> &'static str {
        "ClientCertificateCredential"
    }

    fn get_token(&self, params: &HttpParams) -> Result<AccessToken, String> {
        let audience = format!("{}/{}/oauth2/v2.0/token", authority_host(), self.tenant_id);
        let assertion = self.assertion(&audience)?;
        client_credentials_token(
            self.name(),
            &self.tenant_id,
            &self.client_id,
            ("client_assertion", &assertion),
            params,
        )
    }
}

/// `WorkloadIdentityCredential`: the federated token of `AZURE_FEDERATED_TOKEN_FILE` as the assertion.
pub struct WorkloadIdentity;

impl TokenSource for WorkloadIdentity {
    fn name(&self) -> &'static str {
        "WorkloadIdentityCredential"
    }

    fn get_token(&self, params: &HttpParams) -> Result<AccessToken, String> {
        let name = self.name();
        let (Some(tenant_id), Some(client_id), Some(file)) = (
            env("AZURE_TENANT_ID"),
            env("AZURE_CLIENT_ID"),
            env("AZURE_FEDERATED_TOKEN_FILE"),
        ) else {
            return Err(format!(
                "{name}: Azure Kubernetes environment is not set up for the WorkloadIdentityCredential to work \
                 (AZURE_TENANT_ID, AZURE_CLIENT_ID and AZURE_FEDERATED_TOKEN_FILE)."
            ));
        };
        let assertion =
            std::fs::read_to_string(&file).map_err(|error| format!("{name}: could not read '{file}': {error}"))?;
        client_credentials_token(
            name,
            &tenant_id,
            &client_id,
            ("client_assertion", assertion.trim()),
            params,
        )
    }
}

/// `ManagedIdentityId`: which user-assigned identity, if not the system's.
#[derive(Debug, Clone, Default)]
pub enum IdentityId {
    #[default]
    System,
    ClientId(String),
    ObjectId(String),
    ResourceId(String),
}

/// `ManagedIdentityCredential`: App Service's endpoint (`IDENTITY_ENDPOINT` and `IDENTITY_HEADER`), else the
/// machine's IMDS (`AZURE_POD_IDENTITY_AUTHORITY_HOST` in its place where set).
pub struct ManagedIdentity(pub IdentityId);

impl TokenSource for ManagedIdentity {
    fn name(&self) -> &'static str {
        "ManagedIdentityCredential"
    }

    fn get_token(&self, params: &HttpParams) -> Result<AccessToken, String> {
        let name = self.name();
        let app_service = match test_endpoints() {
            Some((_, endpoint)) => (Some(endpoint), Some("test".to_string())),
            None => (env("IDENTITY_ENDPOINT"), env("IDENTITY_HEADER")),
        };
        let (url, headers, id_names) = match app_service {
            (Some(endpoint), Some(header)) => (
                format!("{endpoint}?api-version=2019-08-01"),
                vec![("X-IDENTITY-HEADER".to_string(), header)],
                ["client_id", "principal_id", "mi_res_id"],
            ),
            _ => {
                let endpoint = env("AZURE_POD_IDENTITY_AUTHORITY_HOST").map_or_else(
                    || IMDS_ENDPOINT.to_string(),
                    |host| format!("{}/metadata/identity/oauth2/token", host.trim_end_matches('/')),
                );
                (
                    format!("{endpoint}?api-version=2018-02-01"),
                    vec![("Metadata".to_string(), "true".to_string())],
                    ["client_id", "object_id", "msi_res_id"],
                )
            }
        };
        let mut url = format!("{url}&resource={}", crate::rest::encode_query(STORAGE_RESOURCE));
        match &self.0 {
            IdentityId::System => {}
            IdentityId::ClientId(id) => url += &format!("&{}={}", id_names[0], crate::rest::encode_query(id)),
            IdentityId::ObjectId(id) => url += &format!("&{}={}", id_names[1], crate::rest::encode_query(id)),
            IdentityId::ResourceId(id) => url += &format!("&{}={}", id_names[2], crate::rest::encode_query(id)),
        }
        // the IMDS of a machine that is not Azure's does not answer: give up soon. The endpoint is this machine's, which
        // a proxy does not reach (it would get its own identity), so it is asked directly. Not logged, as no token
        // request is: its header is a secret
        let params = HttpParams {
            timeout: params.timeout.min(2),
            retries: 0,
            proxy: None,
            logger: client::Logger::default(),
            ..params.clone()
        };
        let response = client::request(Method::Get, &url, &headers, &params)
            .map_err(|error| format!("{name}: no managed identity endpoint available ({})", error.0))?;
        parse_token_response(name, response.status, &response.body)
    }
}

/// `EnvironmentCredential`: a service principal from `AZURE_TENANT_ID`, `AZURE_CLIENT_ID` and
/// `AZURE_CLIENT_SECRET` or `AZURE_CLIENT_CERTIFICATE_PATH`.
pub struct Environment;

impl TokenSource for Environment {
    fn name(&self) -> &'static str {
        "EnvironmentCredential"
    }

    fn get_token(&self, params: &HttpParams) -> Result<AccessToken, String> {
        let (Some(tenant_id), Some(client_id)) = (env("AZURE_TENANT_ID"), env("AZURE_CLIENT_ID")) else {
            return Err(format!("{}: environment is not fully configured.", self.name()));
        };
        if let Some(client_secret) = env("AZURE_CLIENT_SECRET") {
            return ClientSecret {
                tenant_id,
                client_id,
                client_secret,
            }
            .get_token(params);
        }
        if let Some(certificate_path) = env("AZURE_CLIENT_CERTIFICATE_PATH") {
            return ClientCertificate {
                tenant_id,
                client_id,
                certificate_path,
            }
            .get_token(params);
        }
        Err(format!("{}: environment is not fully configured.", self.name()))
    }
}

/// `AzureCliCredential`: `az account get-access-token`, which has a signed-in user's token.
pub struct AzureCli;

impl TokenSource for AzureCli {
    fn name(&self) -> &'static str {
        "AzureCliCredential"
    }

    fn get_token(&self, _params: &HttpParams) -> Result<AccessToken, String> {
        let name = self.name();
        let mut command = std::process::Command::new("az");
        command.args([
            "account",
            "get-access-token",
            "--output",
            "json",
            "--resource",
            STORAGE_RESOURCE,
        ]);
        if let Some(tenant) = env("AZURE_TENANT_ID") {
            command.args(["--tenant", &tenant]);
        }
        let mut child = command
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|error| format!("{name}: Azure CLI not installed ({error})"))?;
        // `AzureCliCredentialOptions::CliProcessTimeout`: 13 seconds
        let deadline = std::time::Instant::now() + Duration::from_secs(13);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("{name}: Azure CLI timed out"));
                }
            }
        }
        let output = child.wait_with_output().map_err(|error| format!("{name}: {error}"))?;
        if !output.status.success() {
            return Err(format!("{name}: {}", String::from_utf8_lossy(&output.stderr).trim()));
        }
        let json: serde_json::Value =
            serde_json::from_slice(&output.stdout).map_err(|_| format!("{name}: the Azure CLI gave no JSON"))?;
        let token = json["accessToken"]
            .as_str()
            .ok_or_else(|| format!("{name}: the Azure CLI gave no accessToken"))?;
        let expires_on = json["expires_on"]
            .as_u64()
            .or_else(|| json["expires_on"].as_str().and_then(|s| s.parse().ok()))
            .unwrap_or_else(|| now_seconds() + 300);
        Ok(AccessToken {
            token: token.to_string(),
            expires_on,
        })
    }
}

/// `ChainedTokenCredential`: the first source that gives a token.
pub struct Chain {
    pub name: &'static str,
    pub sources: Vec<Box<dyn TokenSource>>,
}

impl TokenSource for Chain {
    fn name(&self) -> &'static str {
        self.name
    }

    fn get_token(&self, params: &HttpParams) -> Result<AccessToken, String> {
        let mut errors = Vec::new();
        for source in &self.sources {
            match source.get_token(params) {
                Ok(token) => return Ok(token),
                Err(error) => errors.push(error),
            }
        }
        Err(format!(
            "Failed to get token from {}.\n{}",
            self.name,
            errors.join("\n")
        ))
    }
}

/// `DefaultAzureCredential`: the environment, a workload identity, a managed identity, the Azure CLI.
pub fn default_credential() -> Chain {
    Chain {
        name: "DefaultAzureCredential",
        sources: vec![
            Box::new(Environment),
            Box::new(WorkloadIdentity),
            Box::new(ManagedIdentity(IdentityId::System)),
            Box::new(AzureCli),
        ],
    }
}

/// `CreateChainedTokenCredential`: the providers named in `chain`, separated by `;`.
pub fn chain_credential(chain: &str) -> pintaildb_common::Result<Chain> {
    let mut sources: Vec<Box<dyn TokenSource>> = Vec::new();
    for item in chain.split(';') {
        sources.push(match item {
            "cli" => Box::new(AzureCli),
            "workload_identity" => Box::new(WorkloadIdentity),
            "managed_identity" => Box::new(ManagedIdentity(IdentityId::System)),
            "env" => Box::new(Environment),
            "default" => Box::new(default_credential()),
            _ => {
                return Err(pintaildb_common::Error::new(
                    pintaildb_common::ErrorKind::InvalidInput,
                    format!("Unknown credential provider found: {item}"),
                ));
            }
        });
    }
    Ok(Chain {
        name: "ChainedTokenCredential",
        sources,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_responses() {
        let token = parse_token_response("x", 200, br#"{"access_token":"t","expires_in":3600}"#).unwrap();
        assert_eq!(token.token, "t");
        assert!(token.expires_on > now_seconds() + 3000);
        let token = parse_token_response("x", 200, br#"{"access_token":"t","expires_on":"1700000000"}"#).unwrap();
        assert_eq!(token.expires_on, 1_700_000_000);
        let error =
            parse_token_response("x", 401, br#"{"error":"invalid_client","error_description":"bad"}"#).unwrap_err();
        assert_eq!(error, "x authentication failed (HTTP 401): bad");
    }

    #[test]
    fn chains() {
        assert_eq!(chain_credential("cli;env").unwrap().sources.len(), 2);
        let error = chain_credential("cli;nope").err().unwrap();
        assert_eq!(error.message, "Unknown credential provider found: nope");
    }

    #[test]
    fn pem_blocks_are_read() {
        let text = "x\n-----BEGIN CERTIFICATE-----\nAAEC\nAw==\n-----END CERTIFICATE-----\n";
        assert_eq!(pem_blocks(text, "CERTIFICATE"), vec![vec![0, 1, 2, 3]]);
    }
}
