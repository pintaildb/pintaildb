// Ported from cpp-baseline/src/main/http/http_util.cpp (`HTTPUtil::Request`, its retries) and
// cpp-baseline-httpfs/src/http/httpfs_httplib_client.cpp, at the pintaildb-httpfs commit ../cpp-baseline pins
// @ rust-port-baseline
//
//! The HTTP client of the file systems: HTTP/1.1 over TCP, or over TLS (`tokio-rustls`; the Mozilla roots, or those
//! of `ca_cert_file`; no certificate check where verification is off), on a small tokio runtime of its own. The
//! engine's threads are not async: a request is sent on the runtime and its thread waits for the answer, which works
//! from any thread, also one inside another runtime (the server's). Requests go through `http_proxy` where one is set.
//! Connections are kept per host and used again (`http_keep_alive`), redirects are followed (to another origin without
//! what says who the client is, see [`Redirects`]), and a request that fails
//! to connect, or gets a status that may pass, is sent again (`http_retries`, see [`crate::retry`]), as is a read
//! nothing comes of ([`crate::stalled`]). The
//! thread that waits for the answer checks what stops its query meanwhile ([`pintaildb_common::interrupt`]).

use crate::retry::{Retries, is_throttled};
use crate::stalled::{Ended, Progress, Watched};
use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::client::conn::http1::SendRequest;
use parking_lot::Mutex;
use pintaildb_common::file_system::RemoteAnswers;
use pintaildb_common::interrupt;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

/// `HTTPParams`: what a request is sent with, from the client's settings.
#[derive(Debug, Clone, PartialEq)]
pub struct HttpParams {
    /// `http_timeout`, in seconds: of each attempt, from connecting to the last byte of the body
    pub timeout: u64,
    /// `http_retries`
    pub retries: u64,
    /// `http_retry_wait_ms`
    pub retry_wait_ms: u64,
    /// `http_retry_backoff`
    pub retry_backoff: f64,
    /// `http_keep_alive`
    pub keep_alive: bool,
    /// `ca_cert_file`: the CA certificates (PEM) trusted, in place of the Mozilla roots
    pub ca_cert_file: String,
    /// `VerifyServerCertificate`: whether a server's certificate is checked (`enable_curl_server_cert_verification`,
    /// or a secret's `verify_ssl`)
    pub verify_ssl: bool,
    /// `extra_http_headers` of the setting and the secret, by name as given: the file systems add them to their
    /// requests (the client sends what it is given)
    pub extra_headers: Vec<(String, String)>,
    /// `HTTPFSParams::bearer_token`: the token of an HTTP secret, empty for none. The HTTP file system sends it as
    /// `Authorization`, unless `extra_headers` have one; no log shows it
    pub bearer_token: String,
    /// `http_proxy` (the setting, or a secret's): the proxy requests go through; none where it is empty
    pub proxy: Option<Proxy>,
    /// the counters of the database whose client sends the requests
    pub stats: Stats,
    /// `HTTPFSParams::state`: the counters of the statement that sends the requests; each attempt adds to them
    pub counters: Counters,
    /// Azure's, which adds to them itself (`azure_http_stats`)
    pub azure_counters: Counters,
    /// `HTTPParams::logger`: where each attempt is logged (`HTTPUtil::LogRequest`)
    pub logger: Logger,
    /// what a log entry hides, in place of what `redact_http_logs` says: Azure's own settings
    pub log_redaction: Option<Arc<crate::log::NamedRedaction>>,
    /// `override_response_cache_policy`: what servers say of caching their answers (`Cache-Control`, `Expires`) is
    /// ignored, as the client asked to cache them (`enable_external_file_cache` set, or
    /// `validate_external_file_cache = NO_VALIDATION`)
    pub override_response_cache_policy: bool,
    /// what a redirect to another origin does
    pub redirects: Redirects,
    /// after how long without anything coming a GET or HEAD is sent again (see [`crate::stalled`])
    pub stalled_after_ms: u64,
}

/// An HTTP proxy (`http_proxy`, `http_proxy_username`, `http_proxy_password`): plain HTTP requests go to it in
/// absolute form, HTTPS through a `CONNECT` tunnel, as curl sends them; with a user name, with Basic authentication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proxy {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
}

impl Proxy {
    /// `HTTPUtil::ParseHTTPProxyHost`: `[http://]host[:port]`, port 80 where none is given.
    pub fn parse(value: &str) -> Result<(String, u16), String> {
        let address = value.strip_prefix("http://").unwrap_or(value);
        let parts: Vec<&str> = address.split(':').collect();
        match parts.as_slice() {
            [host] => Ok((host.to_string(), 80)),
            [host, port] => {
                let port = port
                    .parse::<u16>()
                    .map_err(|_| format!("Failed to parse port from http_proxy '{value}'"))?;
                Ok((host.to_string(), port))
            }
            _ => Err(format!("Failed to parse http_proxy '{value}' into a host and port")),
        }
    }

    /// `Proxy-Authorization`, where there is a user name.
    fn authorization(&self) -> Option<String> {
        (!self.username.is_empty()).then(|| {
            format!(
                "Basic {}",
                base64(format!("{}:{}", self.username, self.password).as_bytes())
            )
        })
    }
}

/// Base64 (RFC 4648, padded).
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut result = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let triple = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for index in 0..4 {
            if index <= chunk.len() {
                result.push(ALPHABET[(triple >> (18 - 6 * index) & 63) as usize] as char);
            } else {
                result.push('=');
            }
        }
    }
    result
}

/// The bytes of padded base64 (RFC 4648), `None` where `text` is not that.
pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let sextet = |byte: u8| match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let mut result = Vec::with_capacity(bytes.len() / 4 * 3);
    for (index, chunk) in bytes.chunks(4).enumerate() {
        let last = index + 1 == bytes.len() / 4;
        let padding = chunk.iter().rev().take_while(|&&byte| byte == b'=').count();
        if padding > 2 || (padding > 0 && !last) {
            return None;
        }
        let mut triple = 0u32;
        for &byte in &chunk[..4 - padding] {
            triple = (triple << 6) | u32::from(sextet(byte)?);
        }
        triple <<= 6 * padding;
        result.extend_from_slice(&triple.to_be_bytes()[1..4 - padding]);
    }
    Some(result)
}

/// The counters a request is added to when it ends, if any; parameters that differ in them alone are the same.
#[derive(Debug, Clone, Default)]
pub struct Stats(pub Option<Arc<pintaildb_common::file_system::RemoteStats>>);

impl PartialEq for Stats {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

/// The counters of a statement, if any; parameters that differ in them alone are the same.
#[derive(Debug, Clone, Default)]
pub struct Counters(pub Option<Arc<pintaildb_common::file_system::HttpCounters>>);

impl PartialEq for Counters {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

/// The logger of the statement that sends a request, if any; parameters that differ in it alone are the same.
#[derive(Clone, Default)]
pub struct Logger(pub Option<Arc<dyn pintaildb_common::file_system::HttpLogger>>);

impl std::fmt::Debug for Logger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() {
            "Logger(Some)"
        } else {
            "Logger(None)"
        })
    }
}

impl Logger {
    /// `PINTAILDB_LOG_WARNING(params.logger, message)`; nothing where there is no logger.
    pub fn warn(&self, message: &str) -> pintaildb_common::Result<()> {
        match &self.0 {
            Some(logger) => logger.warn(message),
            None => Ok(()),
        }
    }
}

impl PartialEq for Logger {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl HttpParams {
    /// The `Authorization` of [`HttpParams::bearer_token`], where it is sent: a configured header goes over it, even an
    /// empty one, as curl has it.
    pub(crate) fn bearer_authorization(&self) -> Option<String> {
        let configured = self
            .extra_headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("authorization"));
        (!self.bearer_token.is_empty() && !configured).then(|| format!("Bearer {}", self.bearer_token))
    }
}

impl Default for HttpParams {
    /// `HTTPParams::DEFAULT_*`.
    fn default() -> Self {
        Self {
            timeout: 30,
            retries: 3,
            retry_wait_ms: 100,
            retry_backoff: 4.0,
            keep_alive: true,
            ca_cert_file: String::new(),
            verify_ssl: true,
            extra_headers: Vec::new(),
            bearer_token: String::new(),
            proxy: None,
            stats: Stats::default(),
            counters: Counters::default(),
            azure_counters: Counters::default(),
            logger: Logger::default(),
            log_redaction: None,
            override_response_cache_policy: false,
            redirects: Redirects::Follow,
            stalled_after_ms: 5000,
        }
    }
}

/// What the client does with a redirect to another origin (scheme, host or port) than the request was for. Within its
/// origin a request goes on as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Redirects {
    /// A GET or HEAD goes on with the [`SHAREABLE`] headers alone: credentials, keys and what the client configured are
    /// for the server it named, and stay away to the end of the chain, also where that leads back. Other requests, whose
    /// bodies may hold secrets or the client's data, are refused.
    Follow,
    /// The redirect is the answer, for a caller who has to sign what goes elsewhere ([`redirected_to`]).
    Return,
}

/// The headers that say nothing of who the client is, in lower case.
const SHAREABLE: [&str; 9] = [
    "accept",
    "accept-encoding",
    "accept-language",
    "if-match",
    "if-modified-since",
    "if-none-match",
    "if-range",
    "if-unmodified-since",
    "range",
];

/// The statuses that name another URL to ask, with a `Location`.
fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Where `response` sends the client, if that is another origin than the one that answered
/// ([`Redirects::Return`] gives such answers).
pub(crate) fn redirected_to(response: &Response) -> Option<String> {
    let location = response.header("location").filter(|_| is_redirect(response.status))?;
    let from = Target::parse(&response.url).ok()?;
    let url = redirect_url(&from, location.to_string());
    let same = Target::parse(&url).is_ok_and(|to| from.same_origin(&to));
    (!same).then_some(url)
}

/// The server that gave `response`, if redirects led there from another, that of `url`.
pub(crate) fn redirected_from(url: &str, response: &Response) -> Option<String> {
    let (asked, answered) = (Target::parse(url).ok()?, Target::parse(&response.url).ok()?);
    (!asked.same_origin(&answered)).then(|| answered.origin())
}

/// The scheme, host and port of `url`, without what else it says: a user name or a signature.
pub(crate) fn origin(url: &str) -> String {
    Target::parse(url).map_or_else(|_| "an invalid URL".to_string(), |target| target.origin())
}

/// `RequestType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Head,
    Get,
    Put,
    Post,
    Delete,
    /// ADLS Gen2's append and flush (pintaildb-azure)
    Patch,
}

impl Method {
    /// `EnumUtil::ToString(RequestType)`, as the errors name it.
    pub fn name(self) -> &'static str {
        match self {
            Method::Head => "HEAD",
            Method::Get => "GET",
            Method::Put => "PUT",
            Method::Post => "POST",
            Method::Delete => "DELETE",
            Method::Patch => "PATCH",
        }
    }

    /// Whether sending it twice does what sending it once does, so that it can be retried (all but POST, whose
    /// outcome, as C++'s multipart initialization and completion, is unknown when it gets no answer).
    fn idempotent(self) -> bool {
        self != Method::Post
    }
}

/// A response: its status, its headers (names in lower case) and its body (empty for HEAD).
#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
    /// The URL that answered, after redirects.
    pub url: String,
    /// The reason phrase of the status line, as the server sent it (Azure's errors quote it)
    pub reason: String,
    /// `RetryBudget::ThrottledRetries`: the tries before this answer that the server throttled (429 or 503)
    pub throttled_retries: u32,
}

impl Response {
    /// `HTTPHeaders::GetHeaderValue`, case-insensitively.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// A response without its body.
#[derive(Debug, Clone)]
pub(crate) struct Head {
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub url: String,
}

impl Head {
    pub fn of(response: &Response) -> Self {
        Self {
            status: response.status,
            reason: response.reason.clone(),
            headers: response.headers.clone(),
            url: response.url.clone(),
        }
    }

    pub fn with_body(self, body: Bytes) -> Response {
        Response {
            status: self.status,
            headers: self.headers,
            body,
            url: self.url,
            reason: self.reason,
            throttled_retries: 0,
        }
    }
}

/// Why a request got no response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestError(pub String);

/// How the error of a request that is not to follow a redirect starts.
const REDIRECT_REFUSED: &str = "Refused redirect to another server";

impl RequestError {
    /// Whether another try would end the same way.
    fn is_final(&self) -> bool {
        self.0.starts_with(REDIRECT_REFUSED)
    }
}

/// `HTTPUtil::IsRetryableStatus`.
pub fn is_retryable_status(status: u16) -> bool {
    match status {
        408 | 418 | 429 => true,
        501 | 505 | 511 => false,
        status => (500..600).contains(&status),
    }
}

/// `S3RequestUtil::IsThrottledError`: the statuses of a server that asks for fewer requests.
pub fn is_throttled_status(status: u16) -> bool {
    matches!(status, 429 | 503)
}

/// `S3RequestUtil::IsRequestTimeout`, which `HTTPFSUtil::ShouldRetry` adds to core's statuses: S3 says a request
/// timed out with a 400 whose error document has the code `RequestTimeout`.
pub fn is_s3_request_timeout(response: &Response) -> bool {
    response.status == 400
        && !response.body.is_empty()
        && crate::s3::xml::parse_error(&String::from_utf8_lossy(&response.body))
            .is_some_and(|error| error.code == "RequestTimeout")
}

/// The redirects a request follows (curl's and httplib's default is to follow them).
const MAX_REDIRECTS: usize = 10;

type Sender = SendRequest<http_body_util::Full<Bytes>>;

/// The client: the runtime, the TLS configurations by `ca_cert_file` and verification, and the idle connections by
/// origin and TLS configuration.
struct Client {
    runtime: tokio::runtime::Runtime,
    tls: Mutex<HashMap<(String, bool), Arc<ClientConfig>>>,
    idle: Mutex<HashMap<String, Vec<Sender>>>,
}

fn client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| Client {
        runtime: tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("pintail-http")
            .enable_all()
            .build()
            .expect("the HTTP runtime starts"),
        tls: Mutex::new(HashMap::new()),
        idle: Mutex::new(HashMap::new()),
    })
}

/// `GetCertificateBundle`: the certificates of `ca_cert_file` (read once for each TLS configuration).
fn read_certificates(ca_cert_file: &str) -> Result<Vec<rustls_pki_types::CertificateDer<'static>>, RequestError> {
    use rustls_pki_types::CertificateDer;
    use rustls_pki_types::pem::PemObject;
    CertificateDer::pem_file_iter(ca_cert_file)
        .and_then(|certificates| certificates.collect::<Result<Vec<_>, _>>())
        .map_err(|error| {
            RequestError(format!(
                "Failed to read the CA certificate file \"{ca_cert_file}\": {error}"
            ))
        })
}

/// The TLS configuration of a connection: one that trusts the certificates of `ca_cert_file`, or the Mozilla roots
/// where it is empty (C++ reads the system's bundle), or one that checks no certificate where `verify_ssl` is off
/// (`CURLOPT_SSL_VERIFYPEER` and `VERIFYHOST` 0).
fn tls_config(ca_cert_file: &str, verify_ssl: bool) -> Result<Arc<ClientConfig>, RequestError> {
    let key = (ca_cert_file.to_string(), verify_ssl);
    if let Some(config) = client().tls.lock().get(&key) {
        return Ok(config.clone());
    }
    #[allow(
        deprecated,
        reason = "ring is the provider the build has; rustls advises against it for lack of post-quantum keys"
    )]
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|error| RequestError(error.to_string()))?;
    let config = if verify_ssl {
        let mut roots = RootCertStore::empty();
        if ca_cert_file.is_empty() {
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        } else {
            roots.add_parsable_certificates(read_certificates(ca_cert_file)?);
        }
        builder.with_root_certificates(roots).with_no_client_auth()
    } else {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoCertificateCheck(provider)))
            .with_no_client_auth()
    };
    let config = Arc::new(config);
    client().tls.lock().insert(key, config.clone());
    Ok(config)
}

/// A server certificate verifier that takes any certificate, for verification turned off. The handshake's signatures
/// are still checked against the certificate the server sent.
#[derive(Debug)]
struct NoCertificateCheck(Arc<tokio_rustls::rustls::crypto::CryptoProvider>);

impl tokio_rustls::rustls::client::danger::ServerCertVerifier for NoCertificateCheck {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls_pki_types::CertificateDer<'_>,
        _intermediates: &[rustls_pki_types::CertificateDer<'_>],
        _server_name: &rustls_pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls_pki_types::UnixTime,
    ) -> Result<tokio_rustls::rustls::client::danger::ServerCertVerified, tokio_rustls::rustls::Error> {
        Ok(tokio_rustls::rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls_pki_types::CertificateDer<'_>,
        dss: &tokio_rustls::rustls::DigitallySignedStruct,
    ) -> Result<tokio_rustls::rustls::client::danger::HandshakeSignatureValid, tokio_rustls::rustls::Error> {
        tokio_rustls::rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls_pki_types::CertificateDer<'_>,
        dss: &tokio_rustls::rustls::DigitallySignedStruct,
    ) -> Result<tokio_rustls::rustls::client::danger::HandshakeSignatureValid, tokio_rustls::rustls::Error> {
        tokio_rustls::rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<tokio_rustls::rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// The parts of a URL a request needs.
struct Target {
    tls: bool,
    host: String,
    port: u16,
    /// `host:port` as the Host header gives it
    authority: String,
    path_and_query: String,
}

impl Target {
    fn parse(url: &str) -> Result<Self, RequestError> {
        let uri: hyper::Uri = url
            .parse()
            .map_err(|error| RequestError(format!("Invalid URL \"{url}\": {error}")))?;
        let tls = match uri.scheme_str() {
            Some("https") => true,
            Some("http") => false,
            _ => return Err(RequestError(format!("Invalid URL \"{url}\": not http:// or https://"))),
        };
        let authority = uri
            .authority()
            .ok_or_else(|| RequestError(format!("Invalid URL \"{url}\": no host")))?;
        let host = authority
            .host()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        Ok(Self {
            tls,
            port: authority.port_u16().unwrap_or(if tls { 443 } else { 80 }),
            authority: authority.to_string(),
            host,
            path_and_query: uri.path_and_query().map_or("/", |p| p.as_str()).to_string(),
        })
    }

    fn origin(&self) -> String {
        format!(
            "{}://{}:{}",
            if self.tls { "https" } else { "http" },
            self.host,
            self.port
        )
    }

    fn same_origin(&self, other: &Self) -> bool {
        self.origin().eq_ignore_ascii_case(&other.origin())
    }

    /// The idle connections a request with `params` may use: those to its origin through the same proxy, and over
    /// TLS, made with the same trust (`HTTPFSConnectionConfig::Matches`).
    fn pool_key(&self, params: &HttpParams) -> String {
        let mut key = self.origin();
        if let Some(proxy) = &params.proxy {
            key += &format!(
                " proxy {}:{} {}:{}",
                proxy.host, proxy.port, proxy.username, proxy.password
            );
        }
        if self.tls {
            key += &format!(" {} {}", params.verify_ssl, params.ca_cert_file);
        }
        key
    }

    /// `host:port` as `CONNECT` names it.
    fn connect_authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// A connection to `target`: an idle one, or a new one.
async fn connect(target: &Target, params: &HttpParams, new_connection: bool) -> Result<Sender, RequestError> {
    if params.keep_alive && !new_connection {
        let idle = client()
            .idle
            .lock()
            .get_mut(&target.pool_key(params))
            .and_then(Vec::pop);
        if let Some(mut sender) = idle
            && sender.ready().await.is_ok()
        {
            return Ok(sender);
        }
    }
    let (host, port) = match &params.proxy {
        Some(proxy) => (proxy.host.as_str(), proxy.port),
        None => (target.host.as_str(), target.port),
    };
    #[cfg(test)]
    if let Some(stream) = crate::stalled::tests::connect(port) {
        return handshake(hyper_util::rt::TokioIo::new(stream)).await;
    }
    let mut tcp = crate::connect::connect(host, port)
        .await
        .map_err(|error| RequestError(format!("Could not establish connection ({error})")))?;
    let _ = tcp.set_nodelay(true);
    if target.tls
        && let Some(proxy) = &params.proxy
    {
        tunnel(&mut tcp, target, proxy).await?;
    }
    if target.tls {
        let name = rustls_pki_types::ServerName::try_from(target.host.clone())
            .map_err(|error| RequestError(format!("Invalid host name \"{}\": {error}", target.host)))?;
        let stream = tokio_rustls::TlsConnector::from(tls_config(&params.ca_cert_file, params.verify_ssl)?)
            .connect(name, tcp)
            .await
            .map_err(|error| RequestError(format!("SSL connection failed ({error})")))?;
        handshake(hyper_util::rt::TokioIo::new(stream)).await
    } else {
        handshake(hyper_util::rt::TokioIo::new(tcp)).await
    }
}

/// A `CONNECT` tunnel through `proxy` to `target`, on `tcp`: what goes over it after is the target's.
async fn tunnel(tcp: &mut tokio::net::TcpStream, target: &Target, proxy: &Proxy) -> Result<(), RequestError> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let authority = target.connect_authority();
    let mut request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(authorization) = proxy.authorization() {
        request += &format!("Proxy-Authorization: {authorization}\r\n");
    }
    request += "\r\n";
    let failed = |error: std::io::Error| RequestError(format!("CONNECT tunnel failed ({error})"));
    tcp.write_all(request.as_bytes()).await.map_err(failed)?;
    // the proxy's answer, a byte at a time: what follows it is the target's, which speaks only when spoken to
    let mut answer = Vec::new();
    while !answer.ends_with(b"\r\n\r\n") {
        let byte = tcp.read_u8().await.map_err(failed)?;
        answer.push(byte);
        if answer.len() > 64 * 1024 {
            return Err(RequestError(
                "CONNECT tunnel failed, the proxy's answer is too long".into(),
            ));
        }
    }
    let answer = String::from_utf8_lossy(&answer);
    let status = answer
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse::<u16>().ok())
        .unwrap_or(0);
    if !(200..300).contains(&status) {
        return Err(RequestError(format!("CONNECT tunnel failed, response {status}")));
    }
    Ok(())
}

async fn handshake<T>(io: T) -> Result<Sender, RequestError>
where
    T: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let (sender, connection) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|error| RequestError(format!("Could not establish connection ({error})")))?;
    tokio::spawn(connection);
    Ok(sender)
}

/// One attempt: the request to `url`, which is `target`, and its whole body, within `http_timeout`. `progress` is told
/// of what comes.
#[allow(clippy::too_many_arguments, reason = "what a request is made of")]
async fn attempt(
    method: Method,
    url: &str,
    target: &Target,
    headers: &[(String, String)],
    body: &Bytes,
    params: &HttpParams,
    new_connection: bool,
    progress: &Progress,
) -> Result<Response, RequestError> {
    let mut sender = connect(target, params, new_connection).await?;
    let mut request = hyper::Request::builder()
        .method(match method {
            Method::Head => hyper::Method::HEAD,
            Method::Get => hyper::Method::GET,
            Method::Put => hyper::Method::PUT,
            Method::Post => hyper::Method::POST,
            Method::Delete => hyper::Method::DELETE,
            Method::Patch => hyper::Method::PATCH,
        })
        // through a proxy, a plain request names its target whole
        .uri(match &params.proxy {
            Some(_) if !target.tls => format!("http://{}{}", target.authority, target.path_and_query),
            _ => target.path_and_query.clone(),
        })
        .header(hyper::header::USER_AGENT, USER_AGENT);
    // a signed request (S3) gives the Host it signed, which is the URL's
    if !headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("host")) {
        request = request.header(hyper::header::HOST, target.authority.as_str());
    }
    if !params.keep_alive {
        request = request.header(hyper::header::CONNECTION, "close");
    }
    if !target.tls
        && let Some(authorization) = params.proxy.as_ref().and_then(Proxy::authorization)
    {
        request = request.header(hyper::header::PROXY_AUTHORIZATION, authorization);
    }
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let request = request
        .body(http_body_util::Full::new(body.clone()))
        .map_err(|error| RequestError(error.to_string()))?;
    let response = sender
        .send_request(request)
        .await
        .map_err(|error| RequestError(format!("Failed to read connection ({error})")))?;
    let status = response.status().as_u16();
    // hyper keeps a reason phrase only where it is not the status's own
    let reason = response
        .extensions()
        .get::<hyper::ext::ReasonPhrase>()
        .map(|reason| String::from_utf8_lossy(reason.as_bytes()).into_owned())
        .or_else(|| response.status().canonical_reason().map(str::to_string))
        .unwrap_or_default();
    let headers = response
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_string(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect();
    let head = Head {
        status,
        reason,
        headers,
        url: url.to_string(),
    };
    progress.head(&head);
    let mut body = response.into_body();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|error| RequestError(format!("Failed to read connection ({error})")))?;
        if let Ok(chunk) = frame.into_data() {
            progress.chunk(chunk);
        }
    }
    if params.keep_alive && !sender.is_closed() {
        client()
            .idle
            .lock()
            .entry(target.pool_key(params))
            .or_default()
            .push(sender);
    }
    Ok(head.with_body(progress.take_body()))
}

/// The `User-Agent` of every request.
const USER_AGENT: &str = concat!("pintaildb/", env!("CARGO_PKG_VERSION"));

/// `HTTPUtil::Request`: `method` of `url`, with redirects followed and retries, waited for on this thread.
pub fn request(
    method: Method,
    url: &str,
    headers: &[(String, String)],
    params: &HttpParams,
) -> Result<Response, RequestError> {
    request_with_body(method, url, headers, Bytes::new(), params)
}

/// [`request`] with a body (PUT and POST); a POST is not retried.
pub fn request_with_body(
    method: Method,
    url: &str,
    headers: &[(String, String)],
    body: Bytes,
    params: &HttpParams,
) -> Result<Response, RequestError> {
    let (url, headers, params) = (url.to_string(), headers.to_vec(), params.clone());
    let (send, receive) = std::sync::mpsc::channel();
    let stopped = Arc::new(AtomicBool::new(false));
    let task = client().runtime.spawn({
        let stopped = Arc::clone(&stopped);
        async move {
            let _ = send.send(request_with_retries(method, url, headers, body, params, &stopped).await);
        }
    });
    loop {
        match receive.recv_timeout(STOP_CHECK) {
            Ok(result) => {
                if let Ok(response) = &result {
                    let throttled = response.throttled_retries > 0 || is_throttled(response);
                    RemoteAnswers::count(response.body.len() as u64, throttled);
                }
                return result;
            }
            Err(RecvTimeoutError::Disconnected) => return Err(RequestError("the HTTP runtime stopped".into())),
            Err(RecvTimeoutError::Timeout) => {}
        }
        if !stopped.load(Ordering::Relaxed)
            && let Err(error) = interrupt::check()
        {
            // what writes is answered, but not sent again: who sent it must know what became of it
            stopped.store(true, Ordering::Relaxed);
            if matches!(method, Method::Get | Method::Head) {
                task.abort();
                return Err(RequestError(error.message));
            }
        }
    }
}

/// How often a thread that waits for an answer, or a request that waits to be sent again, checks whether its query
/// was stopped.
pub(crate) const STOP_CHECK: Duration = Duration::from_millis(50);

/// [`request`] on the runtime of the caller.
#[cfg(test)]
pub(crate) async fn request_here(
    method: Method,
    url: String,
    headers: Vec<(String, String)>,
    body: Bytes,
    params: HttpParams,
) -> Result<Response, RequestError> {
    request_with_retries(method, url, headers, body, params, &AtomicBool::new(false)).await
}

async fn request_with_retries(
    method: Method,
    url: String,
    headers: Vec<(String, String)>,
    body: Bytes,
    params: HttpParams,
    stopped: &AtomicBool,
) -> Result<Response, RequestError> {
    let mut retries = Retries::default();
    let logger = params.logger.0.clone().filter(|logger| logger.should_log());
    // `SendRequestOnce`: an attempt is timed and logged where requests are
    let ended = |ended: Ended<'_>| {
        if let Some(counters) = &params.counters.0 {
            count(counters, method, body.len() as u64, ended.received);
        }
        if let Some(logger) = &logger {
            let mut sent = vec![("User-Agent".to_string(), USER_AGENT.to_string())];
            sent.extend(ended.headers.iter().cloned());
            // curl is given the token apart from the headers, so C++ logs no token either, whatever `redact_http_logs`
            // says
            if params.bearer_authorization().is_some() {
                for (_, value) in sent
                    .iter_mut()
                    .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                {
                    *value = crate::log::REDACTED.to_string();
                }
            }
            let attempt = crate::log::Attempt {
                method,
                url: &url,
                headers: &sent,
                start: ended.start,
                duration: ended.duration,
                body_length: body.len() as u64,
                outcome: ended.outcome,
            };
            logger.log(&match &params.log_redaction {
                Some(named) => crate::log::message_hiding(&attempt, named),
                None => crate::log::message(&attempt, logger.redact()),
            });
        }
    };
    loop {
        let result = if matches!(method, Method::Get | Method::Head) && body.is_empty() {
            let watched = Watched {
                method,
                url: &url,
                headers: &headers,
                params: &params,
                ended: &ended,
            };
            watched.send(&mut retries).await
        } else {
            let (start, tick) = (std::time::SystemTime::now(), std::time::Instant::now());
            let progress = Progress::default();
            let result = follow_redirects(method, &url, &headers, &body, &params, false, &progress).await;
            ended(Ended {
                headers: &headers,
                start,
                duration: tick.elapsed(),
                received: result.as_ref().map_or(0, |response| response.body.len() as u64),
                outcome: result.as_ref(),
            });
            result
        };
        let throttled_by = result.as_ref().ok().filter(|response| is_throttled(response));
        let retry = method.idempotent()
            && match &result {
                Ok(response) => {
                    throttled_by.is_some() || is_retryable_status(response.status) || is_s3_request_timeout(response)
                }
                Err(error) => !error.is_final(),
            };
        let tries = retries.used + retries.stalled;
        let wait = if retry && !stopped.load(Ordering::Relaxed) {
            retries.next_wait(&params, throttled_by)
        } else {
            None
        };
        let Some(wait) = wait else {
            if let Some(stats) = &params.stats.0 {
                let (status, read) = match &result {
                    Ok(response) => (Some(response.status), response.body.len() as u64),
                    Err(_) => (None, 0),
                };
                stats.count(status, read, body.len() as u64, tries);
            }
            return result.map(|response| Response {
                throttled_retries: retries.throttled,
                ..response
            });
        };
        let until = tokio::time::Instant::now() + wait;
        while tokio::time::Instant::now() < until {
            tokio::time::sleep_until(until.min(tokio::time::Instant::now() + STOP_CHECK)).await;
            if stopped.load(Ordering::Relaxed) {
                return result.map(|response| Response {
                    throttled_retries: retries.throttled,
                    ..response
                });
            }
        }
    }
}

/// What `HTTPFSCurlClient` records of an attempt, answered or not: its method and the bytes of the two bodies.
fn count(counters: &pintaildb_common::file_system::HttpCounters, method: Method, sent: u64, received: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    let requests = match method {
        Method::Head => &counters.head,
        Method::Get => &counters.get,
        Method::Put => &counters.put,
        Method::Post => &counters.post,
        Method::Delete => &counters.delete,
        // Azure's alone, which counts for itself
        Method::Patch => return,
    };
    requests.fetch_add(1, Relaxed);
    counters.bytes_sent.fetch_add(sent, Relaxed);
    counters.bytes_received.fetch_add(received, Relaxed);
}

/// Whether a `Location` is a URL of its own: it starts with a scheme. One in the query (`/login?next=https://...`) does not
/// make it one.
fn has_scheme(location: &str) -> bool {
    location.split_once("://").is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    })
}

/// The URL that a `Location` of `target`'s answer names.
fn redirect_url(target: &Target, location: String) -> String {
    if has_scheme(&location) {
        return location;
    }
    // as it was asked for: a port only where that had one, and an IPv6 address in its brackets
    let scheme = if target.tls { "https" } else { "http" };
    if location.starts_with("//") {
        // another server's, or this one's by name
        return format!("{scheme}:{location}");
    }
    let server = target.authority.rsplit('@').next().unwrap_or_default();
    if location.starts_with('/') {
        return format!("{scheme}://{server}{location}");
    }
    // beside the file that was asked for, whatever its query has
    let path = target.path_and_query.split('?').next().unwrap_or_default();
    let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
    format!("{scheme}://{server}{folder}/{location}")
}

/// `method` of `url` and of what it redirects to, once.
pub(crate) async fn follow_redirects(
    method: Method,
    url: &str,
    headers: &[(String, String)],
    body: &Bytes,
    params: &HttpParams,
    new_connection: bool,
    progress: &Progress,
) -> Result<Response, RequestError> {
    let mut url = url.to_string();
    let first = Target::parse(&url)?;
    // whether a redirect led to another origin. What comes after it was chosen there, also a way back to the first, which
    // gets no credentials again either
    let mut left = false;
    for _ in 0..=MAX_REDIRECTS {
        let target = Target::parse(&url)?;
        left |= !target.same_origin(&first);
        let headers = if left {
            let shareable = |name: &str| SHAREABLE.iter().any(|allowed| allowed.eq_ignore_ascii_case(name));
            headers.iter().filter(|(name, _)| shareable(name)).cloned().collect()
        } else {
            Cow::Borrowed(headers)
        };
        let response = tokio::time::timeout(
            Duration::from_secs(params.timeout.max(1)),
            attempt(method, &url, &target, &headers, body, params, new_connection, progress),
        )
        .await
        .map_err(|_| RequestError("Timeout".into()))??;
        let location = response.header("location").map(str::to_string);
        match (response.status, location) {
            (status, Some(location)) if is_redirect(status) => {
                url = redirect_url(&target, location);
                let next = Target::parse(&url).map_err(|_| RequestError("The redirect is to an invalid URL".into()))?;
                if !next.same_origin(&first) {
                    if params.redirects == Redirects::Return {
                        return Ok(response);
                    }
                    if !matches!(method, Method::Get | Method::Head) || !body.is_empty() {
                        return Err(RequestError(format!("{REDIRECT_REFUSED} ({})", next.origin())));
                    }
                }
            }
            _ => return Ok(response),
        }
    }
    Err(RequestError(format!("Too many redirects for \"{url}\"")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxies_parse_as_cpp_parses_them() {
        assert_eq!(Proxy::parse("proxy.local"), Ok(("proxy.local".to_string(), 80)));
        assert_eq!(
            Proxy::parse("http://proxy.local:3128"),
            Ok(("proxy.local".to_string(), 3128))
        );
        assert_eq!(
            Proxy::parse("proxy.local:port"),
            Err("Failed to parse port from http_proxy 'proxy.local:port'".to_string())
        );
        assert_eq!(
            Proxy::parse("https://proxy.local:1"),
            Err("Failed to parse http_proxy 'https://proxy.local:1' into a host and port".to_string())
        );
        let proxy = Proxy {
            host: "h".into(),
            port: 1,
            username: "Aladdin".into(),
            password: "open sesame".into(),
        };
        assert_eq!(
            proxy.authorization().as_deref(),
            Some("Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==")
        );
        assert_eq!(
            Proxy {
                username: String::new(),
                ..proxy
            }
            .authorization(),
            None
        );
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
    }

    /// Two servers, the first of which sends `/moved` to the second, and `/here` to a file of its own.
    fn redirecting() -> (crate::test_server::TestServer, crate::test_server::TestServer) {
        let (server, other) = (
            crate::test_server::TestServer::start(),
            crate::test_server::TestServer::start(),
        );
        for server in [&server, &other] {
            server.put("f", b"hello".to_vec());
        }
        let mut redirects = server.behaviour.redirects.lock().unwrap();
        redirects.insert("/moved".into(), other.url("f"));
        redirects.insert("/here".into(), "/f".into());
        drop(redirects);
        (server, other)
    }

    /// The headers of each request `server` got since the last call.
    fn taken(server: &crate::test_server::TestServer) -> Vec<Vec<(String, String)>> {
        let requests = std::mem::take(&mut *server.behaviour.requests.lock().unwrap());
        requests.into_iter().map(|(_, headers)| headers).collect()
    }

    #[test]
    fn what_says_who_the_client_is_stays_with_its_server() {
        let (server, other) = redirecting();
        let secrets = [
            ("Authorization", "Bearer secret"),
            ("Authorization", "AWS4-HMAC-SHA256 Credential=secret"),
            ("Cookie", "id=secret"),
            ("Host", "secret.example"),
            ("X-Api-Key", "secret"),
            ("x-amz-security-token", "secret"),
            ("x-amz-server-side-encryption-customer-key", "secret"),
            ("x-amz-sso_bearer_token", "secret"),
            ("X-IDENTITY-HEADER", "secret"),
        ];
        let range = ("Range".to_string(), "bytes=1-2".to_string());
        for (name, value) in secrets {
            let headers = [(name.to_string(), value.to_string()), range.clone()];
            let ask = |path: &str| request(Method::Get, &server.url(path), &headers, &HttpParams::default()).unwrap();
            assert_eq!(&ask("here").body[..], b"el");
            let here = taken(&server);
            assert_eq!(here.len(), 2, "{name}");
            for request in &here {
                assert!(request.iter().any(|(_, sent)| sent == value), "{name}: {request:?}");
            }
            assert_eq!(&ask("moved").body[..], b"el");
            assert_eq!(taken(&server).len(), 1, "{name}");
            let there = taken(&other);
            assert_eq!(there.len(), 1, "{name}");
            assert!(
                there[0].iter().all(|(_, sent)| !sent.contains("secret")),
                "{name}: {there:?}"
            );
            assert!(there[0].contains(&("range".to_string(), range.1.clone())), "{there:?}");
        }
    }

    #[test]
    fn another_name_or_scheme_is_another_server() {
        use crate::test_server::TestServer;
        let headers = [("Authorization".to_string(), "Bearer secret".to_string())];
        let params = HttpParams {
            verify_ssl: false,
            ..HttpParams::default()
        };
        let plain = TestServer::start();
        let named = plain.url("f").replace("127.0.0.1", "localhost");
        for (server, to, location) in [
            // the same port of this machine, by another name; and from TLS to none, and back
            (plain.clone(), plain.clone(), named),
            (TestServer::start_tls(), plain.clone(), plain.url("f")),
            {
                let tls = TestServer::start_tls();
                (plain.clone(), tls.clone(), tls.url("f"))
            },
        ] {
            to.put("f", b"hello".to_vec());
            let redirects = &server.behaviour.redirects;
            redirects.lock().unwrap().insert("/moved".into(), location.clone());
            let answer = request(Method::Get, &server.url("moved"), &headers, &params).unwrap();
            assert_eq!((&answer.body[..], &answer.url), (&b"hello"[..], &location));
            let sent = |requests: Vec<Vec<(String, String)>>| {
                let has = |headers: &Vec<(String, String)>| headers.iter().any(|(_, value)| value == "Bearer secret");
                requests.iter().map(has).collect::<Vec<_>>()
            };
            if server.port == to.port {
                assert_eq!(sent(taken(&server)), [true, false], "{location}");
            } else {
                assert_eq!(
                    (sent(taken(&server)), sent(taken(&to))),
                    (vec![true], vec![false]),
                    "{location}"
                );
            }
        }
    }

    /// A signed link, as a worker of a cluster gets, has its signature in the URL.
    #[test]
    fn the_query_of_a_url_stays_with_its_server() {
        let (server, other) = redirecting();
        let url = server.url("moved?X-Amz-Signature=secret");
        assert_eq!(
            &request(Method::Get, &url, &[], &HttpParams::default()).unwrap().body[..],
            b"hello"
        );
        assert_eq!(*other.behaviour.targets.lock().unwrap(), ["/f"]);
        assert!(taken(&other)[0].iter().all(|(_, value)| !value.contains("secret")));
    }

    /// `//host/f` is another server, asked with the scheme of the first.
    #[test]
    fn a_redirect_without_a_scheme_goes_to_its_server_without_credentials() {
        let (server, other) = redirecting();
        for (path, to) in [("/bare", &other), ("/own", &server)] {
            let redirects = &server.behaviour.redirects;
            redirects
                .lock()
                .unwrap()
                .insert(path.into(), format!("//127.0.0.1:{}/f", to.port));
        }
        let headers = [("Authorization".to_string(), "Bearer secret".to_string())];
        let has = |headers: &Vec<(String, String)>| headers.iter().any(|(_, value)| value == "Bearer secret");
        let ask = |path: &str| request(Method::Get, &server.url(path), &headers, &HttpParams::default()).unwrap();
        let answer = ask("bare");
        assert_eq!((&answer.body[..], answer.url), (&b"hello"[..], other.url("f")));
        assert_eq!(taken(&server).iter().map(has).collect::<Vec<_>>(), [true]);
        assert_eq!(taken(&other).iter().map(has).collect::<Vec<_>>(), [false]);
        // its own name is no other server
        let answer = ask("own");
        assert_eq!((&answer.body[..], answer.url), (&b"hello"[..], server.url("f")));
        assert_eq!(taken(&server).iter().map(has).collect::<Vec<_>>(), [true, true]);
        let secure = Target::parse("https://data.example:8443/a").unwrap();
        assert_eq!(
            redirect_url(&secure, "//o.example/c".to_string()),
            "https://o.example/c"
        );
    }

    /// A URL in the query of a `Location` is not where it leads.
    #[test]
    fn a_url_in_the_query_of_a_redirect_is_not_its_target() {
        let (server, other) = redirecting();
        let location = format!("/f?next={}", other.url("f"));
        let redirects = &server.behaviour.redirects;
        redirects.lock().unwrap().insert("/login".into(), location.clone());
        let headers = [("Authorization".to_string(), "Bearer secret".to_string())];
        let answer = request(Method::Get, &server.url("login"), &headers, &HttpParams::default()).unwrap();
        assert_eq!(&answer.body[..], b"hello");
        assert_eq!(answer.url, server.url(&location[1..]));
        // it is the same server, which gets what is for it
        let sent = taken(&server);
        assert_eq!(sent.len(), 2);
        for headers in &sent {
            assert!(headers.iter().any(|(_, value)| value == "Bearer secret"), "{headers:?}");
        }
        assert!(taken(&other).is_empty());
        let target = Target::parse("https://data.example/a/b.csv").unwrap();
        for (location, url) in [
            ("https://other.example/c", "https://other.example/c"),
            ("HTTP://other.example/c", "HTTP://other.example/c"),
            ("/c?u=https://o.example/", "https://data.example/c?u=https://o.example/"),
            (
                "c?u=https://o.example/",
                "https://data.example/a/c?u=https://o.example/",
            ),
            ("c/://d", "https://data.example/a/c/://d"),
            ("://d", "https://data.example/a/://d"),
        ] {
            assert_eq!(redirect_url(&target, location.to_string()), url, "{location}");
        }
    }

    #[test]
    fn a_relative_redirect_is_beside_the_file_whatever_its_query_has() {
        let (server, _) = redirecting();
        let redirects = &server.behaviour.redirects;
        redirects.lock().unwrap().insert("/beside".into(), "f".into());
        let url = server.url("beside?from=a/b");
        let answer = request(Method::Get, &url, &[], &HttpParams::default()).unwrap();
        assert_eq!((&answer.body[..], answer.url), (&b"hello"[..], server.url("f")));
        for (asked, url) in [
            ("https://data.example/a/b.csv", "https://data.example/a/c"),
            ("https://data.example/a/b.csv?x=d/e", "https://data.example/a/c"),
            ("https://data.example", "https://data.example/c"),
        ] {
            let target = Target::parse(asked).unwrap();
            assert_eq!(redirect_url(&target, "c".to_string()), url, "{asked}");
        }
    }

    #[test]
    fn a_redirect_keeps_the_server_as_it_was_asked_for() {
        for (asked, url) in [
            ("http://[::1]:8080/a/b", "http://[::1]:8080/c"),
            ("https://[::1]/a/b", "https://[::1]/c"),
            ("https://data.example/a/b", "https://data.example/c"),
            ("https://data.example:8443/a/b", "https://data.example:8443/c"),
        ] {
            let redirected = redirect_url(&Target::parse(asked).unwrap(), "/c".to_string());
            assert_eq!(redirected, url);
            assert!(
                Target::parse(&redirected)
                    .unwrap()
                    .same_origin(&Target::parse(asked).unwrap())
            );
        }
    }

    /// Another server chose that way, and with it what is asked for there.
    #[test]
    fn a_way_back_to_the_first_server_has_no_credentials() {
        let (server, other) = redirecting();
        for (server, from, to) in [
            (&server, "/away", other.url("back")),
            (&other, "/back", server.url("f")),
        ] {
            server.behaviour.redirects.lock().unwrap().insert(from.into(), to);
        }
        let headers = [("Authorization".to_string(), "Bearer secret".to_string())];
        let answer = request(Method::Get, &server.url("away"), &headers, &HttpParams::default()).unwrap();
        assert_eq!(&answer.body[..], b"hello");
        let with = |server| {
            let requests = taken(server);
            let has = |request: &&Vec<(String, String)>| request.iter().any(|(name, _)| name == "authorization");
            (requests.len(), requests.iter().filter(has).count())
        };
        assert_eq!((with(&server), with(&other)), ((2, 1), (1, 0)));
    }

    #[test]
    fn a_body_is_not_sent_to_another_server() {
        let (server, other) = redirecting();
        for method in [Method::Post, Method::Put, Method::Patch, Method::Delete] {
            let body = Bytes::from_static(b"client_secret=secret");
            let error = request_with_body(method, &server.url("moved"), &[], body, &HttpParams::default()).unwrap_err();
            assert!(
                error.is_final() && error.0.contains(&origin(&other.url(""))),
                "{error:?}"
            );
            assert_eq!(taken(&server).len(), 1, "{method:?} is not tried again");
            assert!(taken(&other).is_empty(), "{method:?}");
        }
    }

    #[test]
    fn a_caller_gets_the_redirects_it_wants_to_see() {
        let (server, other) = redirecting();
        let params = HttpParams {
            redirects: Redirects::Return,
            ..HttpParams::default()
        };
        let moved = request(Method::Get, &server.url("moved"), &[], &params).unwrap();
        assert_eq!(redirected_to(&moved), Some(other.url("f")));
        let bare = other.url("f").replace("http:", "");
        let redirects = &server.behaviour.redirects;
        redirects.lock().unwrap().insert("/bare".into(), bare);
        let moved = request(Method::Get, &server.url("bare"), &[], &params).unwrap();
        assert_eq!(redirected_to(&moved), Some(other.url("f")));
        assert!(taken(&other).is_empty());
        // its own are followed
        let here = request(Method::Get, &server.url("here"), &[], &params).unwrap();
        assert_eq!((here.status, redirected_to(&here)), (200, None));
    }

    #[test]
    fn origins_are_scheme_host_and_port() {
        let first = Target::parse("https://data.example/a").unwrap();
        let same = |url: &str| first.same_origin(&Target::parse(url).unwrap());
        for url in ["https://data.example/b", "https://DATA.example:443/b?x=1"] {
            assert!(same(url), "{url}");
        }
        for url in [
            "http://data.example/a",
            "http://data.example:443/a",
            "https://data.example:8443/a",
            "https://data.example.other.example/a",
            "https://sub.data.example/a",
            "https://data.example@other.example/a",
        ] {
            assert!(!same(url), "{url}");
        }
    }

    #[test]
    fn s3_s_request_timeout_is_retried() {
        let response = |status: u16, body: &str| Response {
            status,
            headers: Vec::new(),
            body: Bytes::from(body.to_string()),
            url: String::new(),
            reason: String::new(),
            throttled_retries: 0,
        };
        let timeout = "<Error><Code>RequestTimeout</Code><Message>m</Message></Error>";
        assert!(is_s3_request_timeout(&response(400, timeout)));
        assert!(!is_s3_request_timeout(&response(403, timeout)));
        assert!(!is_s3_request_timeout(&response(
            400,
            "<Error><Code>InvalidPart</Code></Error>"
        )));
        assert!(!is_s3_request_timeout(&response(400, "")));
        assert!(!is_s3_request_timeout(&response(400, "not xml")));
    }

    #[test]
    fn retryable_statuses_are_core_s() {
        for status in [408, 418, 429, 500, 502, 503, 504, 599] {
            assert!(is_retryable_status(status), "{status}");
        }
        for status in [200, 206, 301, 400, 403, 404, 416, 501, 505, 511] {
            assert!(!is_retryable_status(status), "{status}");
        }
    }

    #[test]
    fn urls_give_host_port_and_path() {
        let target = Target::parse("https://example.com/a/b.parquet?x=1").unwrap();
        assert!(target.tls);
        assert_eq!((target.host.as_str(), target.port), ("example.com", 443));
        assert_eq!(target.path_and_query, "/a/b.parquet?x=1");
        let target = Target::parse("http://127.0.0.1:8080/f").unwrap();
        assert!(!target.tls);
        assert_eq!(target.authority, "127.0.0.1:8080");
        assert!(Target::parse("ftp://x/y").is_err());
    }
}
