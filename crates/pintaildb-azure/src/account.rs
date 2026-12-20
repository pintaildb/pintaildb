// Ported from azure-ext/src/azure_storage_account_client.cpp (`ConnectToBlobStorageAccount`,
// `ConnectToDfsStorageAccount`, `GetBlobStorageAccountClient*`, `GetDfsStorageAccountClient*`,
// `GetTransportOptions`, `ConnectionStringMatchStorageAccountName`, `AccountUrl`) and the Azure SDK's
// `_internal::ParseConnectionString`, at the commit cpp-baseline/.github/config/extensions/azure.cmake pins
// @ rust-port-baseline
//
//! Where a path's requests go and what signs them: the best `azure` secret for the path and its provider, else the
//! `azure_*` settings. The result is an [`Account`]: the service URL (Blob Storage's or ADLS Gen2's) and the
//! [`Credential`]. Tokens are not asked for here but by the first request, as the SDK does, so that an error of the
//! identity provider is the file system's "could not open file" error.

use crate::credentials::{self, CachedToken, Credential, IdentityId};
use crate::rest::{self, RequestFailure};
use crate::url::{BLOB_PREFIXES, DFS_PREFIXES, ParsedUrl};
use base64::Engine;
use bytes::Bytes;
use parking_lot::Mutex;
use pintaildb_common::file_system::{FileOpener, SecretRefresher, SecretValues, credentials_refused};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_httpfs::NamedRedaction;
use pintaildb_httpfs::client::{Counters, HttpParams, Logger, Method, Proxy, Response};
use std::sync::Arc;

const DEFAULT_BLOB_ENDPOINT: &str = "blob.core.windows.net";
const DEFAULT_DFS_ENDPOINT: &str = "dfs.core.windows.net";

/// Azurite's well-known account and key (`UseDevelopmentStorage=true`).
const DEVELOPMENT_ACCOUNT: &str = "devstoreaccount1";
const DEVELOPMENT_KEY: &str =
    "Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==";

/// Blob Storage or ADLS Gen2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    Blob,
    Dfs,
}

/// A storage account's service client (`BlobServiceClient`, `DataLakeServiceClient`).
#[derive(Debug, Clone)]
pub struct Account {
    /// the service URL, without a trailing `/`: `https://<account>.<endpoint>`, or a connection string's endpoint
    pub url: String,
    /// the one it connected with
    pub credential: Credential,
    pub params: HttpParams,
    renewal: Option<Arc<Renewal>>,
}

/// What replaces an account's credential when Azure refuses it (C++ has nothing like it): the opener's refresher, which
/// lives as long as the account's requests. Every clone of the account goes on with the new one.
struct Renewal {
    refresher: SecretRefresher,
    path: String,
    parsed: ParsedUrl,
    service: Service,
    now: Mutex<Option<Credential>>,
}

impl std::fmt::Debug for Renewal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Renewal")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl Account {
    /// The account, its credential replaced by the refresher of `opener`, if it has one, when Azure refuses it.
    fn renewed_by(mut self, opener: &dyn FileOpener, path: &str, parsed: &ParsedUrl, service: Service) -> Self {
        self.renewal = opener.secret_refresher().map(|refresher| {
            Arc::new(Renewal {
                refresher,
                path: path.to_string(),
                parsed: parsed.clone(),
                service,
                now: Mutex::new(None),
            })
        });
        self
    }

    /// The credential of a request after `refused` was: the one another thread got meanwhile, or that of the secret as
    /// it is now. `None` if there is no other.
    fn renewed(&self, refused: &Credential) -> Option<Credential> {
        let renewal = self.renewal.as_ref()?;
        let mut now = renewal.now.lock();
        let current = now.as_ref().unwrap_or(&self.credential);
        if current != refused {
            return Some(current.clone());
        }
        let secret = (renewal.refresher)(&renewal.path, &["azure"]).ok().flatten()?;
        let renewed = from_secret(self.params.clone(), &secret, &renewal.parsed, renewal.service).ok()?;
        // the files stay where they are: only what signs the requests is new
        if renewed.credential == *refused {
            return None;
        }
        *now = Some(renewed.credential.clone());
        Some(renewed.credential)
    }

    /// A request to the account, sent once more if Azure refuses its credential, or gives no token for it, and there is
    /// another now.
    pub(crate) fn send(
        &self,
        method: Method,
        url: &str,
        headers: &[(&str, String)],
        body: Bytes,
    ) -> std::result::Result<Response, RequestFailure> {
        let credential = self
            .renewal
            .as_ref()
            .and_then(|renewal| renewal.now.lock().clone())
            .unwrap_or_else(|| self.credential.clone());
        let failure = match rest::send(method, url, headers, body.clone(), &credential, &self.params) {
            Err(failure) => failure,
            answer => return answer,
        };
        let refused = match &failure {
            RequestFailure::Storage(error) => matches!(error.status, 401 | 403),
            RequestFailure::Other(_) => matches!(credential, Credential::Token(_)),
        };
        match refused.then(|| self.renewed(&credential)).flatten() {
            Some(renewed) => rest::send(method, url, headers, body, &renewed, &self.params),
            None => Err(failure),
        }
    }

    /// The URL of `path` in `container`, percent-encoded.
    pub fn url_of(&self, container: &str, path: &str) -> String {
        if path.is_empty() {
            format!("{}/{}", self.url, crate::rest::encode_path(container))
        } else {
            format!(
                "{}/{}/{}",
                self.url,
                crate::rest::encode_path(container),
                crate::rest::encode_path(path)
            )
        }
    }
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

/// `TryGetCurrentSetting(...).ToString()`: the setting as text, empty where it is unset or NULL.
pub fn setting(opener: &dyn FileOpener, name: &str) -> String {
    opener
        .setting(name)
        .filter(|value| !value.is_null())
        .and_then(|value| value.try_to_string().ok())
        .unwrap_or_default()
}

/// A secret's key as text, `None` where it is not set (`TryGetValue(...).IsNull()`).
fn secret_value(secret: &SecretValues, key: &str) -> Option<String> {
    secret
        .values
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
        .filter(|value| !value.is_null())
        .and_then(|value| value.try_to_string().ok())
}

/// `TryGetValue(key, error_on_missing = true)`.
fn required_secret_value(secret: &SecretValues, key: &str) -> Result<String> {
    secret_value(secret, key).ok_or_else(|| {
        invalid(format!(
            "Failed to fetch key '{key}' from secret '{}' of type '{}'",
            secret.name, secret.secret_type
        ))
    })
}

/// `ConnectionStringMatchStorageAccountName`.
fn connection_string_matches(connection_string: &str, account: &str) -> Result<bool> {
    let at = connection_string
        .find("AccountName=")
        .ok_or_else(|| invalid("A invalid connection string has been provided."))?;
    Ok(connection_string[at + 12..].starts_with(account))
}

/// `_internal::ParseConnectionString`: the endpoint of `service` and the credential a connection string gives.
fn from_connection_string(connection_string: &str, service: Service, params: HttpParams) -> Result<Account> {
    let mut values: Vec<(String, String)> = Vec::new();
    for pair in connection_string.split(';').filter(|pair| !pair.trim().is_empty()) {
        let (name, value) = pair
            .split_once('=')
            .ok_or_else(|| invalid("Invalid connection string."))?;
        values.push((name.trim().to_string(), value.trim().to_string()));
    }
    let get = |name: &str| {
        values
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
            .filter(|value| !value.is_empty())
    };
    let development = get("UseDevelopmentStorage").is_some_and(|value| value.eq_ignore_ascii_case("true"));
    let (account, key) = if development {
        (Some(DEVELOPMENT_ACCOUNT.to_string()), Some(DEVELOPMENT_KEY.to_string()))
    } else {
        (get("AccountName"), get("AccountKey"))
    };
    let protocol = get("DefaultEndpointsProtocol").unwrap_or_else(|| "https".to_string());
    let suffix = get("EndpointSuffix").unwrap_or_else(|| "core.windows.net".to_string());
    let (endpoint_key, kind) = match service {
        Service::Blob => ("BlobEndpoint", "blob"),
        Service::Dfs => ("DfsEndpoint", "dfs"),
    };
    let url = if let Some(endpoint) = get(endpoint_key) {
        endpoint
    } else if development && service == Service::Blob {
        format!("http://127.0.0.1:10000/{DEVELOPMENT_ACCOUNT}")
    } else if let Some(account) = &account {
        format!("{protocol}://{account}.{kind}.{suffix}")
    } else {
        return Err(invalid("Cannot find account name in connection string."));
    };
    let credential = if let (Some(account), Some(key)) = (&account, &key) {
        let key = base64::engine::general_purpose::STANDARD
            .decode(key)
            .map_err(|_| invalid("Invalid connection string: the account key is not base64."))?;
        Credential::SharedKey {
            account: account.clone(),
            key,
        }
    } else if let Some(sas) = get("SharedAccessSignature") {
        Credential::Sas(sas)
    } else {
        Credential::Anonymous
    };
    Ok(Account {
        url: url.trim_end_matches('/').to_string(),
        credential,
        params,
        renewal: None,
    })
}

/// `AccountUrl`.
fn account_url(account: &str, endpoint: &str) -> String {
    format!("https://{account}.{endpoint}")
}

/// The proxy of Azure requests as it is set: where it is, and who asks.
#[derive(Default)]
struct ProxyOptions {
    address: String,
    username: String,
    password: String,
}

impl ProxyOptions {
    /// A secret's `http_proxy`, or the environment's `HTTP_PROXY` where it has none (an empty one is no proxy).
    fn of_secret(secret: &SecretValues) -> Self {
        Self {
            address: secret_value(secret, "http_proxy")
                .or_else(|| std::env::var("HTTP_PROXY").ok())
                .unwrap_or_default(),
            username: secret_value(secret, "proxy_user_name").unwrap_or_default(),
            password: secret_value(secret, "proxy_password").unwrap_or_default(),
        }
    }

    /// The settings', `HTTP_PROXY` where `azure_http_proxy` is not there yet (the extension's settings come with
    /// `LOAD azure`, or the first of them that is set).
    fn of_settings(opener: &dyn FileOpener) -> Self {
        Self {
            address: match opener.setting("azure_http_proxy") {
                Some(_) => setting(opener, "azure_http_proxy"),
                None => std::env::var("HTTP_PROXY").unwrap_or_default(),
            },
            username: setting(opener, "azure_proxy_user_name"),
            password: setting(opener, "azure_proxy_password"),
        }
    }

    /// The proxy as curl, which the SDK sends with, reads it: `[http://][user[:password]@]host[:port][/]`, port 1080
    /// where none is given. The user name and password given apart from it win.
    fn parse(self) -> Result<Option<Proxy>> {
        let text = self.address.trim();
        if text.is_empty() {
            return Ok(None);
        }
        let scheme = text.find("://").map_or(0, |at| at + 3);
        let authority = text[scheme..].trim_end_matches('/');
        let (user, host) = authority
            .rsplit_once('@')
            .map_or((None, authority), |(user, host)| (Some(user), host));
        // the address without its credentials
        let failed = |what: &str| invalid(format!("Azure: the HTTP proxy '{}{host}' {what}", &text[..scheme]));
        if scheme > 0 && !text[..scheme].eq_ignore_ascii_case("http://") {
            return Err(failed("is not an http:// one"));
        }
        // the port is after the last `:` that is not within an IPv6 address
        let (host_name, port) = match host.rsplit_once(':') {
            Some((name, port)) if !port.ends_with(']') => {
                let port = port
                    .parse::<u16>()
                    .map_err(|_| failed("has a port that is no number"))?;
                (name, port)
            }
            _ => (host, 1080),
        };
        let host_name = host_name
            .strip_prefix('[')
            .and_then(|name| name.strip_suffix(']'))
            .unwrap_or(host_name);
        if host_name.is_empty() || host_name.contains('/') {
            return Err(failed("has no host"));
        }
        let (user, password) = user.map_or(("", ""), |user| user.split_once(':').unwrap_or((user, "")));
        // a `+` is one here, and not the space of a query
        let given = |option: String, part: &str| {
            if option.is_empty() {
                rest::decode(&part.replace('+', "%2B"))
            } else {
                option
            }
        };
        Ok(Some(Proxy {
            host: host_name.to_string(),
            port,
            username: given(self.username, user),
            password: given(self.password, password),
        }))
    }
}

/// `GetTransportOptions`: `azure_transport_option_type` must be one the SDK knows; the client is pintaildb-httpfs's
/// either way. With it, what `ToClientOptions` sets up for the HTTP log and the statistics of a plan.
fn transport(opener: &dyn FileOpener, proxy: ProxyOptions) -> Result<HttpParams> {
    let transport = setting(opener, "azure_transport_option_type");
    if !transport.is_empty() && transport != "default" && transport != "curl" {
        return Err(invalid(format!(
            "transport_option_type cannot take value '{transport}'"
        )));
    }
    let mut params = pintaildb_httpfs::HttpFileSystem::params(opener);
    params.proxy = proxy.parse()?;
    if setting(opener, "azure_http_stats") == "true" {
        params.azure_counters = Counters(opener.azure_http_state());
    }
    if setting(opener, "azure_http_logging") == "false" {
        params.logger = Logger::default();
    }
    // the settings' defaults hold before they are there; set to nothing, they hide nothing
    let names = |name: &str, default: &str| -> Vec<String> {
        opener
            .setting(name)
            .map_or_else(|| default.to_string(), |_| setting(opener, name))
            .split(';')
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
            .collect()
    };
    params.log_redaction = Some(Arc::new(NamedRedaction {
        query_parameters: names("azure_http_logging_redact_query_params", "sig"),
        headers: names("azure_http_logging_redact_headers", "Authorization")
            .iter()
            .map(|name| name.to_lowercase())
            .collect(),
    }));
    Ok(params)
}

/// `AccountUrl(secret, default_endpoint)`, or the URL's own account where it names one.
fn secret_account_url(secret: &SecretValues, parsed: &ParsedUrl, default_endpoint: &str) -> Result<String> {
    if parsed.is_fully_qualified {
        return Ok(account_url(&parsed.storage_account_name, &parsed.endpoint));
    }
    let endpoint = secret_value(secret, "endpoint").unwrap_or_else(|| default_endpoint.to_string());
    Ok(account_url(&required_secret_value(secret, "account_name")?, &endpoint))
}

/// A token credential shared across queries by `key`.
fn token(key: String, source: Box<dyn credentials::TokenSource>) -> Credential {
    Credential::Token(CachedToken::shared(key, source))
}

/// `GetBlobStorageAccountClient(opener, secret, url)` and `GetDfsStorageAccountClient`: by the secret's provider.
fn from_secret(params: HttpParams, secret: &SecretValues, parsed: &ParsedUrl, service: Service) -> Result<Account> {
    let default_endpoint = match service {
        Service::Blob => DEFAULT_BLOB_ENDPOINT,
        Service::Dfs => DEFAULT_DFS_ENDPOINT,
    };
    let credential = match secret.provider.as_str() {
        "config" => {
            if let Some(connection_string) = secret_value(secret, "connection_string") {
                if parsed.is_fully_qualified
                    && !connection_string_matches(&connection_string, &parsed.storage_account_name)?
                {
                    return Err(invalid(format!(
                        "The provided connection string does not match the storage account named {}",
                        parsed.storage_account_name
                    )));
                }
                return from_connection_string(&connection_string, service, params);
            }
            // no connection string: a public account
            Credential::Anonymous
        }
        "credential_chain" => {
            let chain = secret_value(secret, "chain").unwrap_or_else(|| "default".to_string());
            token(
                format!("chain:{chain}"),
                Box::new(credentials::chain_credential(&chain)?),
            )
        }
        "managed_identity" => {
            let ids = [
                secret_value(secret, "client_id").map(IdentityId::ClientId),
                secret_value(secret, "object_id").map(IdentityId::ObjectId),
                secret_value(secret, "resource_id").map(IdentityId::ResourceId),
            ];
            let mut given = ids.into_iter().flatten();
            let id = given.next().unwrap_or_default();
            if given.next().is_some() {
                return Err(invalid(
                    "Only 1 of client_id, object_id, or resource_id, may be specified with provider managed_identity",
                ));
            }
            token(
                format!("managed_identity:{id:?}"),
                Box::new(credentials::ManagedIdentity(id)),
            )
        }
        "service_principal" => {
            let tenant_id = required_secret_value(secret, "tenant_id")?;
            let client_id = required_secret_value(secret, "client_id")?;
            if let Some(client_secret) = secret_value(secret, "client_secret") {
                token(
                    format!(
                        "client_secret:{tenant_id}:{client_id}:{}",
                        credentials::fingerprint(&client_secret)
                    ),
                    Box::new(credentials::ClientSecret {
                        tenant_id,
                        client_id,
                        client_secret,
                    }),
                )
            } else if let Some(certificate_path) = secret_value(secret, "client_certificate_path") {
                token(
                    format!("client_certificate:{tenant_id}:{client_id}:{certificate_path}"),
                    Box::new(credentials::ClientCertificate {
                        tenant_id,
                        client_id,
                        certificate_path,
                    }),
                )
            } else {
                return Err(invalid(
                    "Failed to fetch key 'client_secret' or 'client_certificate_path' from secret \
                     'service_principal' of type 'azure'",
                ));
            }
        }
        "access_token" => {
            let access_token = required_secret_value(secret, "access_token")?;
            token(
                format!("access_token:{}", credentials::fingerprint(&access_token)),
                Box::new(credentials::StaticToken(access_token)),
            )
        }
        provider => {
            return Err(invalid(format!("Unsupported provider type {provider} for azure")));
        }
    };
    Ok(Account {
        url: secret_account_url(secret, parsed, default_endpoint)?,
        credential,
        params,
        renewal: None,
    })
}

/// Refuses `url`, an account's, with a user name or a query in it, which a SAS could be, for a client that may not
/// give credentials: `azure_endpoint`, `azure_account_name` and the path make it up.
fn check_account_url(url: &str, opener: &dyn FileOpener) -> Result<()> {
    if !opener.takes_credentials() && url.contains(['@', '?']) {
        return Err(credentials_refused("An Azure endpoint with a user name or parameters"));
    }
    Ok(())
}

/// `GetBlobStorageAccountClient(opener, account, endpoint)`: from the `azure_*` settings, with no secret.
fn blob_from_settings(opener: &dyn FileOpener, parsed: &ParsedUrl) -> Result<Account> {
    let params = transport(opener, ProxyOptions::of_settings(opener))?;
    let connection_string = setting(opener, "azure_storage_connection_string");
    if !connection_string.is_empty() && connection_string_matches(&connection_string, &parsed.storage_account_name)? {
        return from_connection_string(&connection_string, Service::Blob, params);
    }
    let endpoint = if parsed.endpoint.is_empty() {
        Some(setting(opener, "azure_endpoint"))
            .filter(|endpoint| !endpoint.is_empty())
            .unwrap_or_else(|| DEFAULT_BLOB_ENDPOINT.to_string())
    } else {
        parsed.endpoint.clone()
    };
    let account = if parsed.storage_account_name.is_empty() {
        setting(opener, "azure_account_name")
    } else {
        parsed.storage_account_name.clone()
    };
    if account.is_empty() {
        return Err(invalid("No valid Azure credentials found!"));
    }
    let url = account_url(&account, &endpoint);
    check_account_url(&url, opener)?;
    let chain = setting(opener, "azure_credential_chain");
    let credential = if chain.is_empty() {
        Credential::Anonymous
    } else {
        token(
            format!("chain:{chain}"),
            Box::new(credentials::chain_credential(&chain)?),
        )
    };
    Ok(Account {
        url,
        credential,
        params,
        renewal: None,
    })
}

/// `LookupSecret`: the best `azure` secret for `path`.
pub fn lookup_secret(opener: &dyn FileOpener, path: &str) -> Result<Option<SecretValues>> {
    opener.secret(path, &["azure"])
}

fn connect_secret(
    opener: &dyn FileOpener,
    path: &str,
    secret: &SecretValues,
    parsed: &ParsedUrl,
    service: Service,
) -> Result<Account> {
    let params = transport(opener, ProxyOptions::of_secret(secret))?;
    Ok(from_secret(params, secret, parsed, service)?.renewed_by(opener, path, parsed, service))
}

/// `ConnectToBlobStorageAccount`.
pub fn connect_blob(opener: &dyn FileOpener, path: &str, parsed: &ParsedUrl) -> Result<Account> {
    match lookup_secret(opener, path)? {
        Some(secret) => connect_secret(opener, path, &secret, parsed, Service::Blob),
        None => blob_from_settings(opener, parsed),
    }
}

/// `ConnectToDfsStorageAccount`.
pub fn connect_dfs(opener: &dyn FileOpener, path: &str, parsed: &ParsedUrl) -> Result<Account> {
    if let Some(secret) = lookup_secret(opener, path)? {
        return connect_secret(opener, path, &secret, parsed, Service::Dfs);
    }
    if !parsed.is_fully_qualified {
        return Err(invalid(format!(
            "Cannot identify the storage account from path '{path}'. To connect anonymously to a storage account \
             easier a fully qualified path has to be provided or secret must be created."
        )));
    }
    let url = account_url(&parsed.storage_account_name, &parsed.endpoint);
    check_account_url(&url, opener)?;
    let params = transport(opener, ProxyOptions::of_settings(opener))?;
    Ok(Account {
        url,
        credential: Credential::Anonymous,
        params,
        renewal: None,
    })
}

/// The scopes of an `azure` secret made without one (`CreateAzureSecretFromConfig` and the others).
pub fn default_secret_scope() -> Vec<String> {
    BLOB_PREFIXES
        .iter()
        .chain(DFS_PREFIXES.iter())
        .map(|prefix| prefix.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const AZURITE: &str = "DefaultEndpointsProtocol=http;AccountName=devstoreaccount1;AccountKey=Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==;BlobEndpoint=http://127.0.0.1:28000/devstoreaccount1;";

    #[test]
    fn proxies() {
        let parse = |address: &str, username: &str, password: &str| {
            ProxyOptions {
                address: address.into(),
                username: username.into(),
                password: password.into(),
            }
            .parse()
            .map(|proxy| proxy.map(|proxy| (proxy.host, proxy.port, proxy.username, proxy.password)))
        };
        let proxy = |host: &str, port, username: &str, password: &str| {
            Some((host.to_string(), port, username.to_string(), password.to_string()))
        };
        assert_eq!(parse("", "john", "doe").unwrap(), None);
        assert_eq!(
            parse("http://proxy:3128/", "john", "doe").unwrap(),
            proxy("proxy", 3128, "john", "doe")
        );
        assert_eq!(parse("proxy", "", "").unwrap(), proxy("proxy", 1080, "", ""));
        assert_eq!(
            parse("http://a:b%40+c@proxy:1", "", "").unwrap(),
            proxy("proxy", 1, "a", "b@+c")
        );
        assert_eq!(
            parse("http://a:b@[::1]:1", "john", "doe").unwrap(),
            proxy("::1", 1, "john", "doe")
        );
        assert_eq!(parse("[::1]", "", "").unwrap(), proxy("::1", 1080, "", ""));
        // an error does not say the password
        for (address, message) in [
            (
                "https://a:b@proxy:1",
                "Azure: the HTTP proxy 'https://proxy:1' is not an http:// one",
            ),
            (
                "a:b@proxy:x",
                "Azure: the HTTP proxy 'proxy:x' has a port that is no number",
            ),
            ("http://", "Azure: the HTTP proxy 'http://' has no host"),
        ] {
            assert_eq!(parse(address, "", "").unwrap_err().message, message);
        }
    }

    #[test]
    fn connection_strings() {
        let account = from_connection_string(AZURITE, Service::Blob, HttpParams::default()).unwrap();
        assert_eq!(account.url, "http://127.0.0.1:28000/devstoreaccount1");
        assert!(matches!(&account.credential, Credential::SharedKey { account, .. } if account == "devstoreaccount1"));
        let account = from_connection_string(AZURITE, Service::Dfs, HttpParams::default()).unwrap();
        assert_eq!(account.url, "http://devstoreaccount1.dfs.core.windows.net");
        let sas = "BlobEndpoint=https://acc.blob.core.windows.net/;SharedAccessSignature=sv=2020&sig=abc";
        let account = from_connection_string(sas, Service::Blob, HttpParams::default()).unwrap();
        assert_eq!(account.url, "https://acc.blob.core.windows.net");
        assert!(matches!(&account.credential, Credential::Sas(sas) if sas == "sv=2020&sig=abc"));
        assert!(connection_string_matches(AZURITE, "devstoreaccount1").unwrap());
        assert!(connection_string_matches(AZURITE, "").unwrap());
        assert!(!connection_string_matches(AZURITE, "other").unwrap());
        assert_eq!(
            connection_string_matches("x", "y").unwrap_err().message,
            "A invalid connection string has been provided."
        );
    }
}
