// Shared Key signing after "Authorize with Shared Key" (learn.microsoft.com/rest/api/storageservices), as the Azure
// SDK's `SharedKeyPolicy` signs; the errors after azure-sdk-for-cpp's `StorageException::CreateFromResponse`, which
// the azure extension (azure-ext/src/azure_*_filesystem.cpp) quotes @ rust-port-baseline
//
//! One request to Azure Storage: its URL, the `x-ms-*` headers every request carries, its authorization (Shared
//! Key, a SAS token in the query, a bearer token, or none), and the error it ends in. The requests go through
//! pintaildb-httpfs's client, with its retries and timeouts.

use crate::credentials::Credential;
use base64::Engine;
use bytes::Bytes;
use pintaildb_common::file_system::HttpCounters;
use pintaildb_httpfs::client::{self, HttpParams, Method, Response};

/// `x-ms-version`: the REST API version of every request.
pub const API_VERSION: &str = "2023-11-03";

/// `StorageException`: a status that is not success, with what Azure said of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageError {
    pub status: u16,
    /// `ErrorCode`: `x-ms-error-code`, or the code of the body
    pub code: String,
    /// `ReasonPhrase`: the status line's
    pub reason: String,
    /// `Message`: the body's, empty for HEAD
    pub message: String,
}

/// Why a request failed.
#[derive(Debug, Clone, PartialEq)]
pub enum RequestFailure {
    /// Azure answered with an error status (`Azure::Storage::StorageException`)
    Storage(StorageError),
    /// no answer, or no token to sign with (`std::exception`: a transport or authentication error)
    Other(String),
}

impl std::fmt::Display for RequestFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RequestFailure::Storage(error) => write!(
                f,
                "{} {}\n{}\nRequest ID: \n\n{}",
                error.status, error.reason, error.message, error.code
            ),
            RequestFailure::Other(message) => f.write_str(message),
        }
    }
}

/// `_internal::UrlEncodePath`: every byte but the unreserved ones and `/`, percent-encoded.
pub fn encode_path(path: &str) -> String {
    encode(path, b"/")
}

/// A query value, percent-encoded but for the unreserved bytes.
pub fn encode_query(value: &str) -> String {
    encode(value, b"")
}

fn encode(text: &str, keep: &[u8]) -> String {
    let mut result = String::with_capacity(text.len());
    for &byte in text.as_bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) || keep.contains(&byte) {
            result.push(byte as char);
        } else {
            result += &format!("%{byte:02X}");
        }
    }
    result
}

pub(crate) fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut result = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(byte) = text.get(i + 1..i + 3).and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            result.push(byte);
            i += 3;
            continue;
        }
        result.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&result).into_owned()
}

/// The path and query of a URL (`http(s)://host[:port]/path?query`).
fn path_and_query(url: &str) -> (&str, &str) {
    let after_scheme = url.find("://").map_or(0, |at| at + 3);
    let path_start = url[after_scheme..].find('/').map_or(url.len(), |at| at + after_scheme);
    let rest = &url[path_start..];
    match rest.split_once('?') {
        Some((path, query)) => (if path.is_empty() { "/" } else { path }, query),
        None => (if rest.is_empty() { "/" } else { rest }, ""),
    }
}

/// `SharedKeyPolicy::GetSignature`'s string to sign (versions from 2015-02-21: an empty `Content-Length` for 0).
pub fn string_to_sign(method: Method, url: &str, headers: &[(String, String)], account: &str) -> String {
    let header = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map_or("", |(_, value)| value.as_str())
    };
    let length = match header("Content-Length") {
        "0" => "",
        length => length,
    };
    let mut text = [
        method.name(),
        header("Content-Encoding"),
        header("Content-Language"),
        length,
        header("Content-MD5"),
        header("Content-Type"),
        "",
        header("If-Modified-Since"),
        header("If-Match"),
        header("If-None-Match"),
        header("If-Unmodified-Since"),
        header("Range"),
    ]
    .join("\n");
    text.push('\n');
    let mut ms_headers: Vec<(String, &str)> = headers
        .iter()
        .filter(|(key, _)| key.to_ascii_lowercase().starts_with("x-ms-"))
        .map(|(key, value)| (key.to_ascii_lowercase(), value.trim()))
        .collect();
    ms_headers.sort();
    for (key, value) in ms_headers {
        text += &format!("{key}:{value}\n");
    }
    let (path, query) = path_and_query(url);
    text += &format!("/{account}{path}");
    let mut parameters: Vec<(String, String)> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decode(name).to_ascii_lowercase(), decode(value))
        })
        .collect();
    parameters.sort();
    let mut previous: Option<String> = None;
    for (name, value) in parameters {
        if previous.as_deref() == Some(name.as_str()) {
            text += &format!(",{value}");
        } else {
            text += &format!("\n{name}:{value}");
            previous = Some(name);
        }
    }
    text
}

/// `Authorization: SharedKey <account>:<signature>`.
pub fn shared_key_authorization(
    method: Method,
    url: &str,
    headers: &[(String, String)],
    account: &str,
    key: &[u8],
) -> String {
    let to_sign = string_to_sign(method, url, headers, account);
    let tag = ring::hmac::sign(&ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key), to_sign.as_bytes());
    let signature = base64::engine::general_purpose::STANDARD.encode(tag.as_ref());
    format!("SharedKey {account}:{signature}")
}

/// Whether a URL's host is this machine's, where a token may go without TLS (an emulator, a test).
fn is_loopback(url: &str) -> bool {
    let after_scheme = url.find("://").map_or(0, |at| at + 3);
    let host = url[after_scheme..].split(['/', '?']).next().unwrap_or_default();
    let host = host.rsplit_once(':').map_or(host, |(host, port)| {
        if port.bytes().all(|b| b.is_ascii_digit()) {
            host
        } else {
            ""
        }
    });
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

/// The error of an answer that is not success: `x-ms-error-code`, else the body's code, and the body's message (XML
/// for Blob Storage, JSON for ADLS Gen2).
pub fn storage_error(response: &Response) -> StorageError {
    let body = String::from_utf8_lossy(&response.body);
    let (mut code, mut message) = (String::new(), String::new());
    if body.trim_start().starts_with('{') {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&body) {
            let error = &json["error"];
            code = error["code"].as_str().unwrap_or_default().to_string();
            message = error["message"].as_str().unwrap_or_default().to_string();
        }
    } else if !body.trim().is_empty() {
        let (xml_code, xml_message) = crate::xml::parse_error(&body);
        code = xml_code;
        message = xml_message;
    }
    if let Some(header) = response.header("x-ms-error-code") {
        code = header.to_string();
    }
    StorageError {
        status: response.status,
        code,
        reason: response.reason.clone(),
        message,
    }
}

/// A request to Azure Storage, signed by `credential`: the answer when it is success (2xx), else the error.
pub fn send(
    method: Method,
    url: &str,
    extra_headers: &[(&str, String)],
    body: Bytes,
    credential: &Credential,
    params: &HttpParams,
) -> Result<Response, RequestFailure> {
    let mut url = url.to_string();
    if let Credential::Sas(token) = credential {
        url.push(if url.contains('?') { '&' } else { '?' });
        url += token.trim_start_matches('?');
    }
    let mut headers: Vec<(String, String)> = vec![
        (
            "x-ms-date".into(),
            httpdate::fmt_http_date(std::time::SystemTime::now()),
        ),
        ("x-ms-version".into(), API_VERSION.into()),
    ];
    headers.extend(
        extra_headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.clone())),
    );
    if matches!(method, Method::Put | Method::Post | Method::Patch) {
        headers.push(("Content-Length".into(), body.len().to_string()));
    }
    match credential {
        Credential::SharedKey { account, key } => {
            let authorization = shared_key_authorization(method, &url, &headers, account, key);
            headers.push(("Authorization".into(), authorization));
        }
        Credential::Token(source) => {
            // `BearerTokenAuthenticationPolicy`: a token goes over TLS only (here also to this machine)
            if !url.starts_with("https://") && !is_loopback(&url) {
                return Err(RequestFailure::Other(
                    "Bearer token authentication is not permitted for non TLS protected (https) endpoints.".to_string(),
                ));
            }
            let token = source.token(params).map_err(RequestFailure::Other)?;
            headers.push(("Authorization".into(), format!("Bearer {token}")));
        }
        Credential::Sas(_) | Credential::Anonymous => {}
    }
    let sent = body.len() as u64;
    let answer = client::request_with_body(method, &url, &headers, body, params);
    if let Some(counters) = &params.azure_counters.0 {
        count(counters, method, sent, answer.as_ref().ok());
    }
    let response = answer.map_err(|error| {
        let host = url.split('/').take(3).collect::<Vec<_>>().join("/");
        RequestFailure::Other(format!("Fail to get a new connection for: {host}. {}", error.0))
    })?;
    if (200..300).contains(&response.status) {
        Ok(response)
    } else {
        Err(RequestFailure::Storage(storage_error(&response)))
    }
}

/// `HttpStatePolicy::Send`: a request counts once, whatever its retries. An answer without a body counts as what its
/// `Content-Length` says, so a HEAD counts as the size of its blob, and a PATCH only by its bytes, as in C++.
fn count(counters: &HttpCounters, method: Method, sent: u64, response: Option<&Response>) {
    use std::sync::atomic::Ordering::Relaxed;
    let requests = match method {
        Method::Head => Some(&counters.head),
        Method::Get => Some(&counters.get),
        Method::Put => Some(&counters.put),
        Method::Post => Some(&counters.post),
        _ => None,
    };
    if let Some(requests) = requests {
        requests.fetch_add(1, Relaxed);
    }
    counters.bytes_sent.fetch_add(sent, Relaxed);
    let received = response.map_or(0, |response| match response.body.len() as u64 {
        0 => response
            .header("content-length")
            .and_then(|length| length.parse().ok())
            .unwrap_or(0),
        length => length,
    });
    counters.bytes_received.fetch_add(received, Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_paths_and_queries() {
        assert_eq!(encode_path("a b/c+d/é.csv"), "a%20b/c%2Bd/%C3%A9.csv");
        assert_eq!(encode_query("AAAA=="), "AAAA%3D%3D");
        assert_eq!(decode("AAAA%3D%3D"), "AAAA==");
    }

    #[test]
    fn string_to_sign_of_a_listing() {
        let headers = vec![
            ("x-ms-date".to_string(), "Fri, 26 Jun 2015 23:39:12 GMT".to_string()),
            ("x-ms-version".to_string(), "2015-02-21".to_string()),
        ];
        let text = string_to_sign(
            Method::Get,
            "https://myaccount.blob.core.windows.net/mycontainer?restype=container&comp=list&prefix=a%2Fb",
            &headers,
            "myaccount",
        );
        assert_eq!(
            text,
            "GET\n\n\n\n\n\n\n\n\n\n\n\nx-ms-date:Fri, 26 Jun 2015 23:39:12 GMT\nx-ms-version:2015-02-21\n\
             /myaccount/mycontainer\ncomp:list\nprefix:a/b\nrestype:container"
        );
    }

    #[test]
    fn errors_from_xml_json_and_headers() {
        let response = Response {
            status: 404,
            headers: vec![("x-ms-error-code".into(), "BlobNotFound".into())],
            body: Bytes::new(),
            url: String::new(),
            reason: "The specified blob does not exist.".into(),
            throttled_retries: 0,
        };
        let error = storage_error(&response);
        assert_eq!(error.code, "BlobNotFound");
        assert_eq!(error.reason, "The specified blob does not exist.");
        let response = Response {
            body: Bytes::from(r#"{"error":{"code":"PathNotFound","message":"The specified path does not exist."}}"#),
            headers: Vec::new(),
            ..response
        };
        let error = storage_error(&response);
        assert_eq!(
            (error.code.as_str(), error.message.as_str()),
            ("PathNotFound", "The specified path does not exist.")
        );
        assert!(is_loopback("http://127.0.0.1:28000/x") && !is_loopback("http://acc.blob.core.windows.net/x"));
    }
}
