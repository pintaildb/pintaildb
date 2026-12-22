//! The webhook a run calls when it fails (`--webhook URL`), and when it runs without errors after a run that failed.
//!
//! A POST of JSON to an `http://` or `https://` URL (checked against the Mozilla roots), over HTTP/1.1, given 10
//! seconds. The body has a `text` line, which Slack, Mattermost, Teams and Discord-style hooks show, and the run's
//! details beside it:
//!
//! ```json
//! { "text": "PintailDB notebook sales.pnb failed at cell 3: ...", "notebook": "sales.pnb", "status": "failed",
//!   "started": "2026-12-13T06:00:00Z", "ms": 812, "cell": 3, "error": "...", "run": "/path/to/the/run" }
//! ```

use std::sync::Arc;
use std::time::Duration;

use tokio_rustls::rustls::{ClientConfig, RootCertStore};

/// How long a call may take, all told.
const TIMEOUT: Duration = Duration::from_secs(10);

/// POSTs `body` to `url`; waits for the answer on a thread of its own, so it can be called from anywhere.
pub fn post(url: &str, body: &serde_json::Value) -> Result<(), String> {
    let url = url.to_string();
    let body = body.to_string();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        runtime.block_on(async {
            tokio::time::timeout(TIMEOUT, send(&url, body))
                .await
                .unwrap_or_else(|_| Err(format!("no answer in {} s", TIMEOUT.as_secs())))
        })
    })
    .join()
    .unwrap_or_else(|_| Err("the webhook's thread stopped".into()))
}

/// Whether `url` is one a webhook can be: `http://` or `https://`, with a host.
pub fn check(url: &str) -> Result<(), String> {
    let parsed: hyper::Uri = url.parse().map_err(|e| format!("--webhook {url}: not a URL: {e}"))?;
    match parsed.scheme_str() {
        Some("http" | "https") if parsed.host().is_some() => Ok(()),
        _ => Err(format!("--webhook {url}: give an http:// or https:// URL")),
    }
}

async fn send(url: &str, body: String) -> Result<(), String> {
    let parsed: hyper::Uri = url.parse().map_err(|e| format!("not a URL: {e}"))?;
    let https = match parsed.scheme_str() {
        Some("https") => true,
        Some("http") => false,
        _ => return Err("not an http:// or https:// URL".into()),
    };
    let host = parsed
        .host()
        .ok_or("no host")?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let port = parsed.port_u16().unwrap_or(if https { 443 } else { 80 });
    let authority = parsed.authority().ok_or("no host")?.to_string();
    let path = parsed.path_and_query().map_or("/", |p| p.as_str()).to_string();
    let tcp = tokio::net::TcpStream::connect((host.as_str(), port))
        .await
        .map_err(|e| format!("connecting to {authority}: {e}"))?;
    let request = hyper::Request::post(path)
        .header(hyper::header::HOST, authority)
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .header(
            hyper::header::USER_AGENT,
            concat!("pintaildb-notebook/", env!("CARGO_PKG_VERSION")),
        )
        .body(http_body_util::Full::new(bytes::Bytes::from(body)))
        .map_err(|e| e.to_string())?;
    let status = if https {
        let name = rustls_pki_types::ServerName::try_from(host).map_err(|e| e.to_string())?;
        let stream = tokio_rustls::TlsConnector::from(tls()?)
            .connect(name, tcp)
            .await
            .map_err(|e| format!("TLS: {e}"))?;
        exchange(stream, request).await?
    } else {
        exchange(tcp, request).await?
    };
    if status.is_success() {
        Ok(())
    } else {
        Err(format!("HTTP status {status}"))
    }
}

async fn exchange<S>(
    stream: S,
    request: hyper::Request<http_body_util::Full<bytes::Bytes>>,
) -> Result<hyper::StatusCode, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, connection) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
        .await
        .map_err(|e| format!("HTTP: {e}"))?;
    tokio::spawn(connection);
    let response = sender.send_request(request).await.map_err(|e| format!("HTTP: {e}"))?;
    Ok(response.status())
}

fn tls() -> Result<Arc<ClientConfig>, String> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    #[allow(
        deprecated,
        reason = "ring is the provider the build has; rustls advises against it for lack of post-quantum keys"
    )]
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}
