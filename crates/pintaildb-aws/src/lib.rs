// Ported from the C++ baseline's aws extension (src/aws_secret.cpp, src/utils/utils.cpp,
// src/create_aws_legacy_function_stubs.cpp), at the commit ../cpp-baseline pins in .github/config/extensions/aws.cmake.
//
//! The `credential_chain` secret provider of PintailDB (`CREATE SECRET (TYPE s3, PROVIDER credential_chain, CHAIN
//! '...')`), a port of the C++ baseline's aws extension, built in. It finds AWS credentials where the AWS SDKs do:
//! the environment, the shared config and credentials files and their profiles, `credential_process`, SSO (the token
//! `aws sso login` caches), STS AssumeRole and AssumeRoleWithWebIdentity, the container endpoint (ECS, EKS Pod
//! Identity) and the instance metadata (IMDSv2).
//!
//! The C++ extension links the AWS SDK for C++; this crate has its own providers instead of the Rust SDK's
//! (`aws-config`): that one would add about 190 crates to the build (among them `aws-lc-sys`, a C library built with
//! CMake, and the generated STS, SSO and SSO-OIDC clients), and the calls the providers make are a few HTTP requests,
//! which the HTTP client of `pintaildb-httpfs` sends. The SigV4 signature of an STS request is made here.
//!
//! The crate gives the credentials and the region; `pintaildb-database` makes the secret (`secret/aws_secrets.rs`), as it
//! does for httpfs's `config` provider.

pub mod chain;
pub mod functions;
pub mod profile;
pub mod providers;

pub use chain::{ChainRequest, Resolved, resolve};

use std::collections::HashMap;

/// `load_aws_credentials`: what calling it says (`CreateAwsLegacyFunctionStubs`).
pub const LOAD_AWS_CREDENTIALS_REMOVED: &str = "load_aws_credentials is no longer supported. Configure AWS \
     credentials with `CREATE SECRET cfg (TYPE S3, PROVIDER credential_chain)`. To use a named profile, add `CHAIN \
     'config', PROFILE 'profile_name'`. See https://duckdb.org/docs/current/core_extensions/aws.";

/// `aws_default_credentials`: the setting that switches the default secrets on and off.
pub const DEFAULT_CREDENTIALS_SETTING: &str = "aws_default_credentials";

/// AWS credentials.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Credentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: String,
    /// when they expire, in milliseconds since the epoch; `None` for credentials that do not
    pub expiration_ms: Option<i64>,
}

impl Credentials {
    /// `AWSCredentials::IsExpired`.
    pub fn is_expired(&self) -> bool {
        self.expiration_ms.is_some_and(|expiration| expiration <= now_ms())
    }
}

/// What the providers read of the process: its environment variables and the home directory. The system's, or for
/// tests a fixed set, so that no test reads the credentials of the machine it runs on.
#[derive(Debug, Clone, Default)]
pub struct Environment {
    fixed: Option<HashMap<String, String>>,
}

/// The environment [`Environment::system`] gives in place of the process's, set by [`set_system_environment`].
static SYSTEM_OVERRIDE: std::sync::Mutex<Option<Environment>> = std::sync::Mutex::new(None);

/// Makes [`Environment::system`] give `environment` (or the process's own again for `None`): for tests of the
/// secrets, which must not read the credentials of the machine they run on.
pub fn set_system_environment(environment: Option<Environment>) {
    *SYSTEM_OVERRIDE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = environment;
}

impl Environment {
    /// The process's own (or the one [`set_system_environment`] set).
    pub fn system() -> Self {
        SYSTEM_OVERRIDE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .unwrap_or(Self { fixed: None })
    }

    /// Only these variables; `HOME` among them is the home directory.
    pub fn fixed(variables: &[(&str, &str)]) -> Self {
        Self {
            fixed: Some(
                variables
                    .iter()
                    .map(|(name, value)| (name.to_string(), value.to_string()))
                    .collect(),
            ),
        }
    }

    /// A variable; an empty one is not set.
    pub fn var(&self, name: &str) -> Option<String> {
        let value = match &self.fixed {
            Some(fixed) => fixed.get(name).cloned(),
            None => std::env::var(name).ok(),
        };
        value.filter(|value| !value.is_empty())
    }

    /// The home directory.
    pub fn home(&self) -> String {
        match &self.fixed {
            Some(fixed) => fixed.get("HOME").cloned().unwrap_or_default(),
            // `Aws::FileSystem::GetHomeDirectory`
            None => std::env::var("HOME")
                .or_else(|_| std::env::var("USERPROFILE"))
                .unwrap_or_default(),
        }
    }

    /// The variables a child process (`credential_process`) gets besides the process's own: the fixed ones.
    pub fn overrides(&self) -> Vec<(String, String)> {
        self.fixed
            .as_ref()
            .map(|fixed| fixed.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default()
    }
}

/// Now, in milliseconds since the epoch.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

/// Days since 1970-01-01 of a civil date (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// An ISO 8601 time (`2026-12-08T10:00:00Z`, with fractions of a second or a `+hh:mm` offset), in milliseconds.
pub fn parse_iso8601_ms(text: &str) -> Option<i64> {
    let text = text.trim();
    let (date, time) = text.split_once(['T', ' '])?;
    let mut date_parts = date.split('-').map(|part| part.parse::<i64>().ok());
    let (year, month, day) = (date_parts.next()??, date_parts.next()??, date_parts.next()??);
    let (clock, offset_ms) = if let Some(clock) = time.strip_suffix(['Z', 'z']) {
        (clock, 0)
    } else if let Some(position) = time.rfind(['+', '-']) {
        let (clock, offset) = time.split_at(position);
        let sign = if offset.starts_with('-') { -1 } else { 1 };
        let (hours, minutes) = offset[1..].split_once(':').unwrap_or((&offset[1..], "0"));
        (
            clock,
            sign * (hours.parse::<i64>().ok()? * 60 + minutes.parse::<i64>().ok()?) * 60_000,
        )
    } else {
        (time, 0)
    };
    let mut clock_parts = clock.split(':');
    let hours: i64 = clock_parts.next()?.parse().ok()?;
    let minutes: i64 = clock_parts.next()?.parse().ok()?;
    let seconds_text = clock_parts.next().unwrap_or("0");
    let (whole, fraction) = seconds_text.split_once('.').unwrap_or((seconds_text, ""));
    let seconds: i64 = whole.parse().ok()?;
    let millis: i64 = format!("{fraction:0<3}")[..3].parse().ok()?;
    let days = days_from_civil(year, month, day);
    Some(((days * 24 + hours) * 60 + minutes) * 60_000 + seconds * 1000 + millis - offset_ms)
}

/// Lower-case hex.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Percent-encoding of everything but the unreserved characters (RFC 3986), as SigV4 wants it.
pub fn url_encode(text: &str) -> String {
    let mut result = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            result.push(byte as char);
        } else {
            result += &format!("%{byte:02X}");
        }
    }
    result
}

/// The text of the first `<name>` element of an XML document (without nested elements of the same name).
pub fn xml_element<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = text.find(&open)? + open.len();
    let end = start + text[start..].find(&close)?;
    Some(&text[start..end])
}

/// The five XML entities.
pub fn xml_unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// The parameters of a credentials request: `timeout` seconds, one retry.
fn http_params(timeout: u64) -> pintaildb_httpfs::client::HttpParams {
    pintaildb_httpfs::client::HttpParams {
        timeout,
        retries: 1,
        retry_wait_ms: 100,
        ..Default::default()
    }
}

fn owned_headers(headers: &[(&str, &str)]) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

/// A status and body, or why there is no response.
pub type HttpResult = std::result::Result<(u16, Vec<u8>), String>;

fn send(
    method: pintaildb_httpfs::client::Method,
    url: &str,
    headers: &[(String, String)],
    body: Vec<u8>,
    timeout: u64,
) -> HttpResult {
    let params = http_params(timeout);
    pintaildb_httpfs::client::request_with_body(method, url, headers, body.into(), &params)
        .map(|response| (response.status, response.body.to_vec()))
        .map_err(|error| error.0)
}

/// GET of `url`.
pub fn http_get(url: &str, headers: &[(&str, &str)], timeout: u64) -> HttpResult {
    send(
        pintaildb_httpfs::client::Method::Get,
        url,
        &owned_headers(headers),
        Vec::new(),
        timeout,
    )
}

/// PUT of `url`, without a body.
pub fn http_put(url: &str, headers: &[(&str, &str)], timeout: u64) -> HttpResult {
    send(
        pintaildb_httpfs::client::Method::Put,
        url,
        &owned_headers(headers),
        Vec::new(),
        timeout,
    )
}

/// The host (and port) of a URL, as `Host` gives it.
fn url_authority(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?']).next().unwrap_or_default()
}

/// POST of a form to `url` (an AWS query API such as STS), signed with SigV4 for `(credentials, region, service)` if
/// given.
pub fn http_post_form(
    url: &str,
    form: &[(&str, String)],
    signer: Option<(&Credentials, &str, &str)>,
    timeout: u64,
) -> HttpResult {
    let body: String = form
        .iter()
        .map(|(name, value)| format!("{}={}", url_encode(name), url_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    let content_type = "application/x-www-form-urlencoded; charset=utf-8";
    let mut headers = vec![("Content-Type".to_string(), content_type.to_string())];
    if let Some((credentials, region, service)) = signer {
        headers = sign("POST", url, &body, content_type, credentials, region, service, None);
    }
    send(
        pintaildb_httpfs::client::Method::Post,
        url,
        &headers,
        body.into_bytes(),
        timeout,
    )
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    ring::hmac::sign(&key, data.as_bytes()).as_ref().to_vec()
}

fn sha256_hex(data: &[u8]) -> String {
    hex(ring::digest::digest(&ring::digest::SHA256, data).as_ref())
}

/// The headers of a SigV4-signed request of `url` (whose query, if any, is in canonical order already) with `body`:
/// `Content-Type`, `Host`, `X-Amz-Date`, `X-Amz-Security-Token` with a session token, and `Authorization`. `stamps`
/// (`%Y%m%d`, `%Y%m%dT%H%M%SZ`) is now when `None`.
#[allow(clippy::too_many_arguments)]
pub fn sign(
    method: &str,
    url: &str,
    body: &str,
    content_type: &str,
    credentials: &Credentials,
    region: &str,
    service: &str,
    stamps: Option<(&str, &str)>,
) -> Vec<(String, String)> {
    let now;
    let (date, datetime) = match stamps {
        Some(stamps) => stamps,
        None => {
            now = pintaildb_httpfs::s3::auth::now_stamps();
            (now.0.as_str(), now.1.as_str())
        }
    };
    let host = url_authority(url);
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let target = rest.find('/').map_or("/", |position| &rest[position..]);
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut canonical_headers = vec![
        ("content-type", content_type.to_string()),
        ("host", host.to_string()),
        ("x-amz-date", datetime.to_string()),
    ];
    if !credentials.session_token.is_empty() {
        canonical_headers.push(("x-amz-security-token", credentials.session_token.clone()));
    }
    let signed_headers = canonical_headers
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(";");
    let canonical_request = format!(
        "{method}\n{path}\n{query}\n{}\n{signed_headers}\n{}",
        canonical_headers
            .iter()
            .map(|(name, value)| format!("{name}:{}\n", value.trim()))
            .collect::<String>(),
        sha256_hex(body.as_bytes())
    );
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{datetime}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let k_date = hmac(format!("AWS4{}", credentials.secret_access_key).as_bytes(), date);
    let k_region = hmac(&k_date, region);
    let k_service = hmac(&k_region, service);
    let k_signing = hmac(&k_service, "aws4_request");
    let signature = hex(&hmac(&k_signing, &string_to_sign));
    let mut headers = vec![
        ("Content-Type".to_string(), content_type.to_string()),
        ("Host".to_string(), host.to_string()),
        ("X-Amz-Date".to_string(), datetime.to_string()),
    ];
    if !credentials.session_token.is_empty() {
        headers.push(("X-Amz-Security-Token".to_string(), credentials.session_token.clone()));
    }
    headers.push((
        "Authorization".to_string(),
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            credentials.access_key_id
        ),
    ));
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso8601_times() {
        assert_eq!(parse_iso8601_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso8601_ms("2030-01-02T03:04:05Z"), Some(1_893_553_445_000));
        assert_eq!(parse_iso8601_ms("2030-01-02T03:04:05.250Z"), Some(1_893_553_445_250));
        assert_eq!(parse_iso8601_ms("2030-01-02T04:04:05+01:00"), Some(1_893_553_445_000));
        assert_eq!(parse_iso8601_ms("2030-01-02T03:04:05UTC"), None);
        assert_eq!(parse_iso8601_ms("garbage"), None);
    }

    /// The example of the SigV4 documentation ("Signature Version 4 signing process": IAM ListUsers), whose signature
    /// is known.
    #[test]
    fn sigv4_signature() {
        let credentials = Credentials {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            ..Default::default()
        };
        let headers = sign(
            "GET",
            "https://iam.amazonaws.com/?Action=ListUsers&Version=2010-05-08",
            "",
            "application/x-www-form-urlencoded; charset=utf-8",
            &credentials,
            "us-east-1",
            "iam",
            Some(("20150830", "20150830T123600Z")),
        );
        let authorization = &headers.iter().find(|(name, _)| name == "Authorization").unwrap().1;
        assert_eq!(
            authorization,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/iam/aws4_request, \
             SignedHeaders=content-type;host;x-amz-date, \
             Signature=5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7"
        );
    }

    #[test]
    fn url_encoding() {
        assert_eq!(
            url_encode("arn:aws:iam::1:role/x y"),
            "arn%3Aaws%3Aiam%3A%3A1%3Arole%2Fx%20y"
        );
    }
}
