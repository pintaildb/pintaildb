// Ported from cpp-baseline-httpfs/src/http/httpfs.cpp and cpp-baseline-httpfs/src/http/http_request.cpp (`HTTPFileSystem`,
// `HTTPFileHandle`), and cpp-baseline-httpfs/src/http/http_settings.cpp, at the commit ../cpp-baseline pins
// (.github/config/extensions/httpfs.cmake) @ rust-port-baseline
//
//! The remote file systems of PintailDB (docs/OBJECT_STORAGE_DESIGN.md §4.2), a port of the C++ baseline's `httpfs` extension:
//! [`HttpFileSystem`] here, and [`s3::S3FileSystem`] (`s3://`, `gs://`, `r2://`, ...) in `s3`; S3 files can also be
//! written (uploads), HTTP files only read.
//!
//! [`HttpFileSystem`] reads `http://` and `https://` files. A file is opened with a HEAD request
//! for its size, ETag and last-modified time (a ranged GET of its first bytes where HEAD is refused), and read with
//! range requests. A server that answers a range with another length (the whole file, with a 200) has the file kept in
//! the query's downloads, which its other handles read too, with C++'s warning (`auto_fallback_to_full_download`);
//! an S3 handle does not fall back, as in C++, and that is an error.
//!
//! What an open learns goes into the opener's metadata cache (the query's, or the database's with
//! `enable_http_metadata_cache`), and an open that finds it there sends no HEAD.
//!
//! With `force_download`, an open downloads the whole file with one GET and sends no HEAD; a file smaller than
//! `force_download_threshold`, or one the server gives no size for, is downloaded whole after its HEAD. The handles
//! of one query share a file's download (the opener's download cache).
//!
//! `extra_http_headers` (the setting, then a secret's) are added to every request, and the `bearer_token` of an HTTP
//! secret as `Authorization`. A redirect to another origin takes none of them along.
//!
//! Requests go through `http_proxy` (the setting, or a secret's) where one is set.
//!
//! Differences from C++, for now: the client is this crate's own (`client.rs`), not curl or httplib.

pub mod client;
pub mod connect;
mod grants;
mod log;
mod url_credentials;
pub use log::NamedRedaction;
mod retry;
pub mod s3;
mod stalled;
mod status;
#[cfg(any(test, feature = "test-server"))]
pub mod test_server;

use bytes::Bytes;
use client::{HttpParams, Method, RequestError, Response};
pub use grants::{GrantedFiles, object};
use parking_lot::Mutex;
use pintaildb_common::file_system::metadata_cache::now_micros;
use pintaildb_common::file_system::{
    CachedMetadata, Download, FileHandle, FileOpener, FileStats, FileSystem, ObjectVersion, OpenFlags,
};
use pintaildb_common::{Error, ErrorKind, Result};
pub use s3::S3FileSystem;
pub use status::status_message;

/// A setting of the extension: its name, type, default (`None` for NULL) and description.
#[derive(Debug, Clone, Copy)]
pub struct Setting {
    pub name: &'static str,
    pub ty: &'static str,
    pub default: Option<&'static str>,
    pub description: &'static str,
}

const fn setting(
    name: &'static str,
    ty: &'static str,
    default: Option<&'static str>,
    description: &'static str,
) -> Setting {
    Setting {
        name,
        ty,
        default,
        description,
    }
}

/// The settings of the database (not of the extension) the file systems read: the proxy's (`HTTPParams::Initialize`).
/// `async_threads` bounds how many listings a glob sends at once (`TaskScheduler::NumberOfAsyncThreads`).
pub const DATABASE_SETTINGS: &[&str] = &[
    "http_proxy",
    "http_proxy_username",
    "http_proxy_password",
    "async_threads",
    "validate_external_file_cache",
];

/// The settings the file systems ask whether the client set (`TryGetCurrentUserSetting`), not only their values.
pub const USER_SETTINGS: &[&str] = &["enable_external_file_cache"];

/// `HTTPSettings::Register` and `S3Settings::Register`: the settings of the extension, in the order C++ registers
/// them. Those this crate reads are marked in [`HttpFileSystem::params`] and `s3::auth`; the S3 settings it has no
/// use for yet (the uploader's, ...) come with the steps that use them.
pub const SETTINGS: &[Setting] = &[
    setting(
        "http_timeout",
        "UBIGINT",
        Some("30"),
        "HTTP timeout read/write/connection/retry (in seconds)",
    ),
    setting("http_retries", "UBIGINT", Some("3"), "HTTP retries on I/O error"),
    setting("http_retry_wait_ms", "UBIGINT", Some("100"), "Time between retries"),
    setting(
        "http_retry_backoff",
        "FLOAT",
        Some("4.0"),
        "Backoff factor for exponentially increasing retry wait time",
    ),
    setting(
        "http_keep_alive",
        "BOOLEAN",
        Some("true"),
        "Keep alive connections. Setting this to false can help when running into connection failures",
    ),
    setting(
        "extra_http_headers",
        "MAP(VARCHAR, VARCHAR)",
        None,
        "Extra HTTP headers added to every request",
    ),
    setting(
        "force_download",
        "BOOLEAN",
        Some("false"),
        "Forces upfront download of file",
    ),
    setting(
        "force_download_threshold",
        "UBIGINT",
        Some("0"),
        "Forces upfront download of files smaller than the given size in bytes",
    ),
    setting(
        "auto_fallback_to_full_download",
        "BOOLEAN",
        Some("true"),
        "Allows automatically falling back to full file downloads when possible.",
    ),
    setting(
        "allow_asterisks_in_http_paths",
        "BOOLEAN",
        Some("false"),
        "Allow '*' character in URLs users can query",
    ),
    setting(
        "enable_curl_server_cert_verification",
        "BOOLEAN",
        Some("true"),
        "Enable server side certificate verification for CURL backend.",
    ),
    setting(
        "enable_server_cert_verification",
        "BOOLEAN",
        Some("false"),
        "Enable server side certificate verification.",
    ),
    setting(
        "ca_cert_file",
        "VARCHAR",
        Some(""),
        "Path to a custom certificate file for self-signed certificates.",
    ),
    setting(
        "unsafe_disable_etag_checks",
        "BOOLEAN",
        Some("false"),
        "Disable checks on ETag consistency",
    ),
    setting(
        "httpfs_enable_credential_refresh",
        "BOOLEAN",
        Some("true"),
        "Enable credential refresh for HTTPFS S3 secrets",
    ),
    setting(
        "s3_version_id_pinning",
        "BOOLEAN",
        Some("false"),
        "Pin S3 reads to a specific object version for consistency",
    ),
    setting(
        "s3_enable_deprecated_url_parameters",
        "BOOLEAN",
        None,
        "Enable deprecated S3 URL parameters. NULL disables them by default; false permanently disables them for this \
         database instance.",
    ),
    setting("s3_region", "VARCHAR", None, "S3 Region"),
    setting("s3_access_key_id", "VARCHAR", None, "S3 Access Key ID"),
    setting("s3_secret_access_key", "VARCHAR", None, "S3 Access Key"),
    setting("s3_session_token", "VARCHAR", None, "S3 Session Token"),
    setting("s3_endpoint", "VARCHAR", None, "S3 Endpoint"),
    setting("s3_url_style", "VARCHAR", Some("vhost"), "S3 URL style"),
    setting("s3_use_ssl", "BOOLEAN", Some("true"), "S3 use SSL"),
    setting(
        "s3_use_global_endpoint",
        "BOOLEAN",
        Some("false"),
        "Address S3 buckets of unknown region through s3.amazonaws.com, which routes to their region and reports a \
         wrong region in a way a browser can read",
    ),
    setting("s3_kms_key_id", "VARCHAR", None, "S3 KMS Key ID"),
    setting(
        "s3_url_compatibility_mode",
        "BOOLEAN",
        Some("false"),
        "Disable Globs and Query Parameters on S3 URLs",
    ),
    setting(
        "s3_requester_pays",
        "BOOLEAN",
        Some("false"),
        "S3 use requester pays mode",
    ),
    setting(
        "gcs_user_project",
        "VARCHAR",
        None,
        "GCS billing project for Requester Pays",
    ),
    setting(
        "s3_url_scheme_aliases",
        "VARCHAR[]",
        None,
        "Additional URL schemes routed to the S3-compatible filesystem (e.g. ['oss', 'cos']). Can only be set \
         globally; secrets for aliased schemes need an explicit SCOPE.",
    ),
    setting(
        "s3_allow_recursive_globbing",
        "BOOLEAN",
        Some("true"),
        "Whether globs on S3-like storage are optimized with recursive strategy (alternative is listing)",
    ),
    setting(
        "s3_list_concurrency",
        "UBIGINT",
        Some("256"),
        "Maximum number of concurrent LIST requests issued while expanding an S3 glob. The window is also bounded by \
         async_threads + 1 and shrinks automatically when the server throttles.",
    ),
    setting(
        "s3_uploader_max_filesize",
        "VARCHAR",
        Some("80GB"),
        "Maximum size of an S3 upload",
    ),
    setting(
        "s3_uploader_max_parts_per_file",
        "UBIGINT",
        Some("10000"),
        "Maximum number of parts in an S3 multipart upload",
    ),
];

/// `HTTPFileSystem`.
#[derive(Debug, Default)]
pub struct HttpFileSystem;

impl HttpFileSystem {
    /// `HTTPFSParams::ReadFrom`: the request parameters from the client's settings, their defaults where it has none.
    pub fn params(opener: &dyn FileOpener) -> HttpParams {
        let text = |name: &str| opener.setting(name).and_then(|value| value.try_to_string().ok());
        let mut params = HttpParams::default();
        if let Some(timeout) = text("http_timeout").and_then(|t| t.parse().ok()) {
            params.timeout = timeout;
        }
        if let Some(retries) = text("http_retries").and_then(|t| t.parse().ok()) {
            params.retries = retries;
        }
        if let Some(wait) = text("http_retry_wait_ms").and_then(|t| t.parse().ok()) {
            params.retry_wait_ms = wait;
        }
        if let Some(backoff) = text("http_retry_backoff").and_then(|t| t.parse().ok()) {
            params.retry_backoff = backoff;
        }
        if let Some(keep_alive) = text("http_keep_alive") {
            params.keep_alive = keep_alive != "false";
        }
        if let Some(file) = text("ca_cert_file") {
            params.ca_cert_file = file;
        }
        // the default client is curl's (`HTTPFSCurlUtil::GetDefaultVerifySSL`); `enable_server_cert_verification` is
        // httplib's, which this client is not
        if let Some(verify) = text("enable_curl_server_cert_verification") {
            params.verify_ssl = verify != "false";
        }
        params.stats = client::Stats(opener.remote_stats());
        params.logger = client::Logger(opener.http_logger());
        // `HTTPFSParams::ReadFrom` and `InitializeRequestState`: a client that set `enable_external_file_cache` (to
        // true), or that does not validate the cache, caches what servers send whatever they say of it
        let cache_set = opener
            .user_setting("enable_external_file_cache")
            .and_then(|value| value.try_to_string().ok())
            .is_some_and(|value| value == "true");
        let unvalidated =
            text("validate_external_file_cache").is_some_and(|value| value.eq_ignore_ascii_case("NO_VALIDATION"));
        params.override_response_cache_policy = cache_set || unvalidated;
        params
    }

    /// [`HttpFileSystem::params`] of a request of `path`, with `extra_http_headers` and what the best secret of
    /// `types` for it says (`ReadSecrets`): its `verify_ssl` overrides the setting (`override_verify_ssl`), and its
    /// `extra_http_headers` are merged over the setting's, a header at a time. Its `bearer_token` counts where `types`
    /// has `http`: a GCS secret's is `s3::auth`'s.
    pub fn params_for(path: &str, opener: &dyn FileOpener, types: &[&str]) -> Result<HttpParams> {
        url_credentials::check(path, opener)?;
        let mut params = Self::params(opener);
        params.counters = client::Counters(opener.http_state());
        if let Some(headers) = opener.setting("extra_http_headers") {
            merge_extra_headers(&mut params.extra_headers, &headers)?;
        }
        // `HTTPParams::Initialize`: the database's proxy
        let text = |name: &str| {
            opener
                .setting(name)
                .filter(|value| !value.is_null())
                .and_then(|value| value.try_to_string().ok())
                .unwrap_or_default()
        };
        let (mut proxy, mut username, mut password) = (
            text("http_proxy"),
            text("http_proxy_username"),
            text("http_proxy_password"),
        );
        let secret = opener.secret(path, types)?;
        let key = |key: &str| {
            secret.as_ref().and_then(|secret| {
                secret
                    .values
                    .iter()
                    .find(|(name, value)| name.eq_ignore_ascii_case(key) && !value.is_null())
                    .map(|(_, value)| value)
            })
        };
        // `ReadSecrets`: the secret's proxy, where it names one, and its credentials, where it has them
        if let Some(secret_proxy) = key("http_proxy").and_then(|value| value.try_to_string().ok())
            && !secret_proxy.is_empty()
        {
            proxy = secret_proxy;
        }
        if let Some(value) = key("http_proxy_username").and_then(|value| value.try_to_string().ok()) {
            username = value;
        }
        if let Some(value) = key("http_proxy_password").and_then(|value| value.try_to_string().ok()) {
            password = value;
        }
        if !proxy.is_empty() {
            let (host, port) =
                client::Proxy::parse(&proxy).map_err(|message| Error::new(ErrorKind::InvalidInput, message))?;
            params.proxy = Some(client::Proxy {
                host,
                port,
                username,
                password,
            });
        }
        if let Some(verify) = key("verify_ssl").and_then(|value| value.try_to_string().ok()) {
            params.verify_ssl = !verify.eq_ignore_ascii_case("false");
        }
        if let Some(headers) = key("extra_http_headers") {
            merge_extra_headers(&mut params.extra_headers, headers)?;
        }
        if types.contains(&"http")
            && let Some(token) = key("bearer_token").and_then(|value| value.try_to_string().ok())
        {
            params.bearer_token = token;
        }
        Ok(params)
    }
}

/// `MergeExtraHeaders`: the headers of the map `headers` over those of `target`, by name as given.
fn merge_extra_headers(target: &mut Vec<(String, String)>, headers: &pintaildb_common::value::Value) -> Result<()> {
    use pintaildb_common::value::ValueData;
    if headers.is_null() {
        return Ok(());
    }
    let ValueData::List(entries) = headers.data() else {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!(
                "extra_http_headers must be a MAP(VARCHAR, VARCHAR), got \"{}\"",
                headers.logical_type()
            ),
        ));
    };
    for entry in entries {
        let ValueData::Struct(pair) = entry.data() else {
            continue;
        };
        let [key, value] = pair.as_slice() else {
            continue;
        };
        let key = key.try_to_string()?;
        if value.is_null() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("extra_http_headers value for \"{key}\" must not be NULL"),
            ));
        }
        let value = value.try_to_string()?;
        match target.iter_mut().find(|(name, _)| *name == key) {
            Some(slot) => slot.1 = value,
            None => target.push((key, value)),
        }
    }
    Ok(())
}

/// `HTTPRequestSnapshot::CreateRequest`: a request's own headers, and `extra_http_headers` over them; a `Range` of
/// those only on a request that reads a range (`RunHeadRequest` and `RunGetRequest` drop it). With a bearer token, its
/// `Authorization` (`HTTPFSCurlClient`'s `ConfigureCredentials`).
fn with_extra_headers(headers: &[(String, String)], params: &HttpParams, ranged: bool) -> Vec<(String, String)> {
    let mut result = headers.to_vec();
    for (name, value) in &params.extra_headers {
        if !ranged && name.eq_ignore_ascii_case("range") {
            continue;
        }
        result.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
        result.push((name.clone(), value.clone()));
    }
    if let Some(authorization) = params.bearer_authorization() {
        result.push(("Authorization".to_string(), authorization));
    }
    result
}

/// The error of a request that got no response (`HTTPUtil::Request`, its last lines).
fn request_error(error: RequestError, method: Method, url: &str) -> Error {
    // a query that was stopped says so
    if let Err(stopped) = pintaildb_common::interrupt::check() {
        return stopped;
    }
    Error::new(
        ErrorKind::Io,
        format!("{} error for HTTP {} to '{url}'", error.0, method.name()),
    )
}

/// `HTTPFileSystem::GetHTTPError`: a response whose status is not what the request needed.
fn status_error(response: &Response, method: Method, url: &str) -> Error {
    let details = if response.status == 416 {
        " This could mean the file was changed. Try disabling the pintaildb http metadata cache if enabled, and confirm \
         the server supports range requests."
            .to_string()
    } else if matches!(response.status, 401 | 403)
        && let Some(server) = client::redirected_from(url, response)
    {
        format!(
            " The request was redirected to {server}, and tokens and configured headers are not sent on to another server. \
             If the file is there, use its URL on that server, with a secret for it if it needs one."
        )
    } else {
        retry::throttled_hint(response)
    };
    Error::new(
        ErrorKind::Http,
        format!(
            "HTTP {} error on '{url}' (HTTP {} {}){details}",
            method.name(),
            response.status,
            status_message(response.status)
        ),
    )
    .with_status(response.status)
}

/// `HTTPFileInfoParser::TryParseContentRange`: the size of the whole file in `bytes a-b/size`.
fn content_range_size(response: &Response) -> Option<u64> {
    let range = response.header("content-range")?;
    range.rsplit_once('/')?.1.trim().parse().ok()
}

/// `HTTPFileInfoParser::TryParseContentLength`.
fn content_length(response: &Response) -> Option<u64> {
    response.header("content-length")?.trim().parse().ok()
}

/// What an open learns of a file (`HTTPMetadataCacheEntry`).
#[derive(Debug, Clone)]
struct FileInfo {
    size: u64,
    etag: String,
    last_modified: Option<i64>,
    /// `cache_valid_until`: until when the server said its answer is fresh, in microseconds since 1970
    valid_until: Option<i64>,
    /// the whole file, where the server sent it all
    body: Option<Bytes>,
    /// `object_version`: the version the store served, where it keeps them (S3 with `s3_version_id_pinning`, GCS)
    object_version: Option<ObjectVersion>,
    /// `properties["s3_region"]`: the region S3 redirected the file's requests to
    region: Option<String>,
}

impl FileInfo {
    /// `HTTPFileHandle::ReadFileInfo`, of a response to a request sent at `request_time` and answered at
    /// `response_time` (microseconds since 1970).
    fn from_response(
        response: &Response,
        whole: bool,
        request_time: i64,
        response_time: i64,
        params: &HttpParams,
    ) -> Self {
        let size = content_range_size(response)
            .or_else(|| content_length(response))
            .unwrap_or(0);
        let last_modified = response.header("last-modified").and_then(http_date_micros);
        Self {
            size,
            etag: response.header("etag").unwrap_or_default().to_string(),
            last_modified,
            // `ApplyCachePolicy`, then `GetCacheValidUntil`
            valid_until: response_valid_until(response, request_time, response_time, params),
            body: whole.then(|| response.body.clone()),
            object_version: None,
            region: None,
        }
    }

    /// `InitializeFromCacheEntry`.
    fn from_cached(entry: CachedMetadata) -> Self {
        Self {
            size: entry.size,
            etag: entry.etag,
            last_modified: entry.last_modified,
            valid_until: entry.valid_until,
            body: None,
            object_version: entry.object_version,
            region: entry.region,
        }
    }

    /// `InitializeFromCacheEntry` of a whole file: its size is what came.
    fn from_download(download: &Download) -> Self {
        Self {
            size: download.body.len() as u64,
            body: Some(download.body.clone()),
            ..Self::from_cached(download.metadata.clone())
        }
    }

    /// `GetCacheEntry`.
    fn cache_entry(&self) -> CachedMetadata {
        CachedMetadata {
            size: self.size,
            last_modified: self.last_modified,
            etag: self.etag.clone(),
            valid_until: self.valid_until,
            object_version: self.object_version.clone(),
            region: self.region.clone(),
        }
    }
}

/// An HTTP date (`Last-Modified`, `Expires`, `Date`) in microseconds since 1970.
fn http_date_micros(text: &str) -> Option<i64> {
    let time = httpdate::parse_http_date(text.trim()).ok()?;
    let since = time.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(since.as_micros()).ok()
}

/// `GetCacheControlDirectives`: the directives of every `Cache-Control` header, trimmed.
fn cache_control_directives(response: &Response) -> Vec<&str> {
    response
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("cache-control"))
        .flat_map(|(_, value)| value.split(','))
        .map(str::trim)
        .collect()
}

/// `HasCacheControlDirective`.
fn has_cache_control_directive(response: &Response, name: &str) -> bool {
    cache_control_directives(response).into_iter().any(|directive| {
        let directive_name = directive.split_once('=').map_or(directive, |(name, _)| name);
        directive_name.trim().eq_ignore_ascii_case(name)
    })
}

/// `TryGetCacheControlSeconds`: the seconds of the directive `name`, `Ok(None)` where it is not there, and `Err` where
/// it is there twice or its value is not a number of seconds.
fn cache_control_seconds(response: &Response, name: &str) -> std::result::Result<Option<i64>, ()> {
    let mut found = None;
    for directive in cache_control_directives(response) {
        let Some((directive_name, value)) = directive.split_once('=') else {
            continue;
        };
        if !directive_name.trim().eq_ignore_ascii_case(name) {
            continue;
        }
        if found.is_some() {
            return Err(());
        }
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .unwrap_or(value);
        found = Some(non_negative_seconds(value).ok_or(())?);
    }
    Ok(found)
}

/// `TryParseNonNegativeSeconds`.
fn non_negative_seconds(text: &str) -> Option<i64> {
    text.trim().parse::<i64>().ok().filter(|seconds| *seconds >= 0)
}

/// `HTTPFileSystem::ComputeCacheValidUntil` (RFC 9111): until when a response is fresh, by `s-maxage`, `max-age` or
/// `Expires`, less its age; `Some(i64::MIN)` where it is not fresh at all, `None` where it says nothing of it.
fn compute_cache_valid_until(response: &Response, request_time: i64, response_time: i64) -> Option<i64> {
    const NEVER: Option<i64> = Some(i64::MIN);
    const MICROS_PER_SEC: i64 = 1_000_000;
    if has_cache_control_directive(response, "no-cache") {
        return NEVER;
    }
    let Ok(mut lifetime) = cache_control_seconds(response, "s-maxage") else {
        return NEVER;
    };
    if lifetime.is_none() {
        let Ok(max_age) = cache_control_seconds(response, "max-age") else {
            return NEVER;
        };
        lifetime = max_age;
    }
    let expires = response.header("expires");
    if lifetime.is_none()
        && let Some(expires) = expires.and_then(http_date_micros)
    {
        let reference = match response.header("date") {
            Some(date) => http_date_micros(date),
            None => Some(response_time),
        };
        if let Some(micros) = reference.and_then(|reference| expires.checked_sub(reference)) {
            lifetime = Some(micros / MICROS_PER_SEC);
        }
    }
    let Some(lifetime) = lifetime else {
        return if expires.is_some() { NEVER } else { None };
    };
    // its age: `Age`, the time the request took, and how old `Date` says it is
    let age = response.header("age").and_then(non_negative_seconds).unwrap_or(0);
    let (Some(age_micros), Some(delay)) = (age.checked_mul(MICROS_PER_SEC), response_time.checked_sub(request_time))
    else {
        return NEVER;
    };
    let Some(mut current_age) = age_micros.checked_add(delay.max(0)) else {
        return NEVER;
    };
    if let Some(date) = response.header("date").and_then(http_date_micros) {
        let Some(apparent) = response_time.checked_sub(date) else {
            return NEVER;
        };
        current_age = current_age.max(apparent.max(0));
    }
    match lifetime.checked_mul(MICROS_PER_SEC) {
        Some(freshness) if lifetime > 0 && current_age < freshness => {
            response_time.checked_add(freshness - current_age).or(NEVER)
        }
        _ => NEVER,
    }
}

/// `HTTPFileHandle::ApplyCachePolicy`: [`compute_cache_valid_until`], and never fresh where the response is not to be
/// stored (`no-store`), not to be shared (`private`) or varies by a header the request sent of its own
/// (`VaryProhibitsReuse`: `Vary: *`, one of `extra_http_headers`, or, beyond C++, `Authorization` with a bearer token);
/// nothing where the client overrides what servers say (`override_response_cache_policy`).
fn response_valid_until(
    response: &Response,
    request_time: i64,
    response_time: i64,
    params: &HttpParams,
) -> Option<i64> {
    if params.override_response_cache_policy {
        return None;
    }
    let varies = response
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("vary"))
        .flat_map(|(_, value)| value.split(','))
        .map(str::trim)
        .any(|field| {
            field == "*"
                || (field.eq_ignore_ascii_case("authorization") && !params.bearer_token.is_empty())
                || params
                    .extra_headers
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case(field))
        });
    if has_cache_control_directive(response, "no-store") || has_cache_control_directive(response, "private") || varies {
        return Some(i64::MIN);
    }
    compute_cache_valid_until(response, request_time, response_time)
}

/// `HTTPFileHandle::cache_valid_until`: until when what a handle read may be reused, from its open
/// (`InitializeFromCacheEntry`, nothing where the client overrides what servers say), and made earlier by the answers
/// to its reads (`ApplyCachePolicy`).
#[derive(Debug)]
pub(crate) struct Freshness {
    until: Mutex<Option<i64>>,
    params: HttpParams,
}

impl Freshness {
    pub(crate) fn new(info: &FileInfo, params: &HttpParams) -> Self {
        Self {
            until: Mutex::new(if params.override_response_cache_policy {
                None
            } else {
                info.valid_until
            }),
            params: params.clone(),
        }
    }

    /// `ApplyCachePolicy` of a read's answer, to a request sent at `request_time`: the earlier deadline is kept.
    pub(crate) fn apply(&self, response: &Response, request_time: i64) {
        if !(200..300).contains(&response.status) {
            return;
        }
        let Some(valid_until) = response_valid_until(response, request_time, now_micros(), &self.params) else {
            return;
        };
        let mut until = self.until.lock();
        if until.is_none_or(|until| valid_until < until) {
            *until = Some(valid_until);
        }
    }

    /// `GetCacheValidUntil`.
    pub(crate) fn get(&self) -> Option<i64> {
        *self.until.lock()
    }
}

/// `HTTPFileHandle::Initialize` with `TryGetMetadataCache`: what `fetch` says of `url`, unless the opener's cache has
/// it (fresh, for a query's cache); what it says goes into the cache where that keeps it (always for the database's
/// cache, while fresh for a query's: `CanReuseCachedData`).
fn file_info_through_cache(
    url: &str,
    opener: &dyn FileOpener,
    fetch: impl FnOnce() -> Result<Option<FileInfo>>,
) -> Result<Option<FileInfo>> {
    let cache = opener.metadata_cache();
    if let Some(cache) = &cache
        && let Some(entry) = cache.find(url, now_micros())
    {
        return Ok(Some(FileInfo::from_cached(entry)));
    }
    let info = fetch()?;
    if let (Some(cache), Some(info)) = (&cache, &info) {
        let entry = info.cache_entry();
        if cache.overrides_response_cache_policy() || entry.is_fresh(now_micros()) {
            cache.insert(url, entry);
        }
    }
    Ok(info)
}

/// `EraseGlobalCacheEntry` of an opener: the database's metadata cache forgets `url`, where the opener uses it.
pub(crate) fn forget_global(url: &str, opener: &dyn FileOpener) {
    if let Some(cache) = opener
        .metadata_cache()
        .filter(|cache| cache.overrides_response_cache_policy())
    {
        cache.erase(url);
    }
}

/// A boolean setting of the opener, false where it has none.
pub(crate) fn opener_flag(opener: &dyn FileOpener, name: &str) -> bool {
    opener
        .setting(name)
        .and_then(|value| value.try_to_string().ok())
        .is_some_and(|value| value == "true")
}

/// How a handle gets its file (`TryInitializeRead`, `InitializeFileInfo`): the download another handle of the query
/// made of it, with no request (`TryLoadFileInfoWithoutRequest`); the whole of it up front with `force_download`, else
/// its metadata, and the whole of it after where it is smaller than `force_download_threshold`
/// or the server gave no size. `head` asks the server (or the metadata cache) of the file, `None` where it is not
/// there; `get` downloads it, through the query's download cache, which the handles of a file share, `None` where it
/// is not there and the caller asked for that (`ReturnNullIfNotExists`). `downloaded` checks a download the open reads
/// from, which may be another handle's (`ValidateCachedFile` in `FullDownload`): it knows no ETag, as the download is
/// what the handle reads, only an object version the handle must read.
fn open_file_info(
    url: &str,
    opener: &dyn FileOpener,
    head: impl FnOnce() -> Result<Option<FileInfo>>,
    get: impl FnOnce() -> Result<Option<FileInfo>>,
    downloaded: impl FnOnce(&FileInfo) -> Result<()>,
) -> Result<Option<(FileInfo, ReadCheck)>> {
    if let Some(download) = opener.download_cache().and_then(|cache| cache.find(url)) {
        return Ok(Some((FileInfo::from_download(&download), ReadCheck::default())));
    }
    if opener_flag(opener, "force_download") {
        let info = full_download(url, opener, get)?;
        if let Some(info) = &info {
            downloaded(info)?;
        }
        return Ok(info.map(|info| (info, ReadCheck::default())));
    }
    let Some(mut info) = head()? else {
        return Ok(None);
    };
    if info.body.is_some() {
        return Ok(Some((info, ReadCheck::default())));
    }
    let threshold = opener
        .setting("force_download_threshold")
        .and_then(|value| value.try_to_string().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    if info.size == 0 || info.size < threshold {
        // what is read is the download, whatever ETag the HEAD saw
        let Some(whole) = full_download(url, opener, get)? else {
            return Ok(None);
        };
        downloaded(&whole)?;
        info.size = whole.size;
        info.body = whole.body;
        return Ok(Some((info, ReadCheck::default())));
    }
    let check = ReadCheck::new(&info.etag, opener);
    Ok(Some((info, check)))
}

/// `HTTPFileSystem::FullDownload`: the whole of `url`, from the query's download cache where another handle got it,
/// else by `get`; `None` where `get` found no file (which is not kept).
fn full_download(
    url: &str,
    opener: &dyn FileOpener,
    get: impl FnOnce() -> Result<Option<FileInfo>>,
) -> Result<Option<FileInfo>> {
    // the error of a download: `None` for no file
    let fetch = || -> std::result::Result<Download, Option<Error>> {
        let mut info = get().map_err(Some)?.ok_or(None)?;
        let body = info.body.take().unwrap_or_default();
        Ok(Download {
            metadata: CachedMetadata {
                size: body.len() as u64,
                ..info.cache_entry()
            },
            body,
        })
    };
    let download = match opener.download_cache() {
        Some(cache) => cache.get_or_download(url, fetch),
        None => fetch().map(std::sync::Arc::new),
    };
    match download {
        Ok(download) => Ok(Some(FileInfo::from_download(&download))),
        Err(None) => Ok(None),
        Err(Some(error)) => Err(error),
    }
}

/// `HTTPFileSystem::FullDownload` of an `http(s)://` file: a GET without a range; `None` for a 404 where
/// `missing_is_none`. A handle that read the file before downloads it under its read check (`RunGetRequest`): the GET
/// asks for the ETag the handle opened, and its answer must have it.
fn download_file(
    url: &str,
    params: &HttpParams,
    missing_is_none: bool,
    check: Option<&ReadCheck>,
) -> Result<Option<FileInfo>> {
    let request_time = now_micros();
    let condition = check.map(ReadCheck::headers).unwrap_or_default();
    let headers = with_extra_headers(&condition, params, false);
    let response =
        client::request(Method::Get, url, &headers, params).map_err(|e| request_error(e, Method::Get, url))?;
    if let Some(check) = check {
        check.check(url, &response)?;
    }
    let response_time = now_micros();
    if response.status == 404 && missing_is_none {
        return Ok(None);
    }
    if response.status != 200 {
        return Err(status_error(&response, Method::Get, url));
    }
    Ok(Some(FileInfo::from_response(
        &response,
        true,
        request_time,
        response_time,
        params,
    )))
}

/// `HTTPFileHandle::RequestFileInfo` and `RetryFileInfoWithRange`: what the server says of `url`, or `None` where it
/// says there is no such file.
fn file_info(url: &str, params: &HttpParams) -> Result<Option<FileInfo>> {
    let request_time = now_micros();
    let headers = with_extra_headers(&[], params, false);
    let head = client::request(Method::Head, url, &headers, params).map_err(|e| request_error(e, Method::Head, url))?;
    let response_time = now_micros();
    if head.status == 200 {
        return Ok(Some(FileInfo::from_response(
            &head,
            false,
            request_time,
            response_time,
            params,
        )));
    }
    if head.status == 404 {
        return Ok(None);
    }
    // one that asks for fewer requests was asked often enough by now, and a GET would be as many again
    if head.status == 301 || retry::is_throttled(&head) {
        return Err(status_error(&head, Method::Head, url));
    }
    // a server that refuses HEAD: the first two bytes, whose Content-Range has the size
    let range = [("Range".to_string(), "bytes=0-1".to_string())];
    let request_time = now_micros();
    let range = with_extra_headers(&range, params, true);
    let get = client::request(Method::Get, url, &range, params).map_err(|e| request_error(e, Method::Get, url))?;
    let response_time = now_micros();
    match get.status {
        206 | 202 => Ok(Some(FileInfo::from_response(
            &get,
            false,
            request_time,
            response_time,
            params,
        ))),
        200 => Ok(Some(FileInfo::from_response(
            &get,
            true,
            request_time,
            response_time,
            params,
        ))),
        404 => Ok(None),
        _ => Err(status_error(&get, Method::Get, url)),
    }
}

/// `StripETagQuotes`.
fn strip_etag_quotes(etag: &str) -> &str {
    if etag.len() >= 2 && etag.starts_with('"') && etag.ends_with('"') {
        &etag[1..etag.len() - 1]
    } else {
        etag
    }
}

/// `IsStrongETag`: a quoted ETag that is not weak (`W/`), of visible characters.
fn is_strong_etag(etag: &str) -> bool {
    let etag = etag.trim();
    etag.len() >= 2
        && etag.starts_with('"')
        && etag.ends_with('"')
        && etag[1..etag.len() - 1]
            .bytes()
            .all(|byte| byte > 0x20 && byte != 0x22 && byte != 0x7F)
}

/// `HTTPReadConfig` of a handle: how its reads check that the file is still the one it opened, unless
/// `unsafe_disable_etag_checks`. A read asks for the ETag the open saw (`If-Match`, where it is strong); the server's
/// 412 (`ThrowIfReadConditionFailed`), or an answer with another ETag (`ValidateResponseVersion`), is an error, and
/// the database's metadata cache forgets the file (`EraseGlobalCacheEntry`).
#[derive(Debug, Clone, Default)]
pub(crate) struct ReadCheck {
    /// the ETag reads must have; empty for no check
    etag: String,
    /// `If-Match`
    condition: Option<String>,
    /// the database's metadata cache, where the opener used it
    global_cache: Option<std::sync::Arc<pintaildb_common::file_system::MetadataCache>>,
}

impl ReadCheck {
    /// `BuildReadConfig` of a file whose open saw `etag`.
    pub(crate) fn new(etag: &str, opener: &dyn FileOpener) -> Self {
        let disabled = opener
            .setting("unsafe_disable_etag_checks")
            .and_then(|value| value.try_to_string().ok())
            .is_some_and(|value| value == "true");
        if disabled {
            return Self::default();
        }
        Self {
            etag: etag.to_string(),
            condition: is_strong_etag(etag).then(|| etag.trim().to_string()),
            global_cache: opener
                .metadata_cache()
                .filter(|cache| cache.overrides_response_cache_policy()),
        }
    }

    /// `ApplyReadCondition`: the headers a read sends besides its range.
    pub(crate) fn headers(&self) -> Vec<(String, String)> {
        self.condition
            .iter()
            .map(|etag| ("If-Match".to_string(), etag.clone()))
            .collect()
    }

    /// The error of a read of `url` answered with `response`, where it says the file changed.
    pub(crate) fn check(&self, url: &str, response: &Response) -> Result<()> {
        if response.status == 412
            && let Some(condition) = &self.condition
        {
            self.forget(url);
            return Err(Error::new(
                ErrorKind::Http,
                format!("ETag on reading file \"{url}\" changed after it was opened: the server rejected {condition}"),
            ));
        }
        if !(200..300).contains(&response.status) || self.etag.is_empty() {
            return Ok(());
        }
        let Some(returned) = response.header("etag").filter(|etag| !etag.is_empty()) else {
            return Ok(());
        };
        if strip_etag_quotes(returned) == strip_etag_quotes(&self.etag) {
            return Ok(());
        }
        self.forget(url);
        Err(Error::new(
            ErrorKind::Http,
            format!(
                "ETag on reading file \"{url}\" was initially {} and now it returned {returned}, this likely means the \
                 remote file has changed.\nFor parquet or similar single table sources, consider retrying the query, \
                 for persistent FileHandles such as databases consider `DETACH` and re-`ATTACH` \nYou can disable \
                 checking etags via `SET unsafe_disable_etag_checks = true;`",
                self.etag
            ),
        ))
    }

    /// `ApplyReadCondition` of a read that names its object version (`condition = {}`): it asks for no ETag, and
    /// still checks the one it gets.
    pub(crate) fn without_condition(self) -> Self {
        Self {
            condition: None,
            ..self
        }
    }

    /// A check whose object version is checked in place of the ETag (`validate_etag = false`): it only forgets the
    /// file when that check fails.
    pub(crate) fn without_etag(self) -> Self {
        Self {
            etag: String::new(),
            condition: None,
            ..self
        }
    }

    /// `EraseGlobalCacheEntry`.
    pub(crate) fn forget(&self, url: &str) {
        if let Some(cache) = &self.global_cache {
            cache.erase(url);
        }
    }
}

/// `RangeRequestNotSupportedException::MESSAGE`.
const RANGE_NOT_SUPPORTED: &str = "Content-Length from server mismatches requested range, server may not support range \
                                   requests. You can try to resolve this by enabling `SET force_download=true`";

/// `HTTPRangeRequestContext::ValidateContentLength`: whether a server answered a range of `len` bytes with another
/// length, as one that ignores ranges does, sending the whole file with a 200. Without `Content-Length`, the length of
/// what came.
fn ignored_range(response: &Response, len: usize) -> bool {
    let sent = response
        .header("content-length")
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(response.body.len() as u64);
    sent != len as u64
}

/// `HTTPFileSystem::ValidateCachedFile`: what a handle's reads ask of a whole download of its file, which another
/// handle of the query may have made after the file changed. The download must have the ETag the handle opened, where
/// it checks one and both have one, and the GCS generation it reads.
#[derive(Debug, Clone, Default)]
pub(crate) struct CachedCheck {
    read: ReadCheck,
    /// the GCS generation reads must be of, and whether the URL chose it (`object_version`, which a download that
    /// names no generation passes) or the open saw it (`GCS_GENERATION_MATCH`, which it does not)
    generation: Option<(String, bool)>,
}

impl CachedCheck {
    /// The check of a handle whose reads check `read`.
    pub(crate) fn new(read: &ReadCheck) -> Self {
        Self {
            read: read.clone(),
            generation: None,
        }
    }

    /// The check of a handle whose reads must be of `generation` (chosen by the URL, or seen by the open).
    pub(crate) fn with_generation(self, generation: Option<(String, bool)>) -> Self {
        Self { generation, ..self }
    }

    /// The error of a download of `url` with `metadata`, where it is not the version the handle reads; the database's
    /// metadata cache then forgets the file (`EraseGlobalCacheEntry`).
    pub(crate) fn check(&self, url: &str, metadata: &CachedMetadata) -> Result<()> {
        let actual = match &metadata.object_version {
            Some(ObjectVersion::GcsGeneration(generation)) => Some(generation.as_str()),
            _ => None,
        };
        let version_matches = match &self.generation {
            None => true,
            Some((wanted, true)) => metadata.object_version.is_none() || actual == Some(wanted.as_str()),
            Some((wanted, false)) => actual == Some(wanted.as_str()),
        };
        let expected = &self.read.etag;
        let etag_matches = expected.is_empty()
            || metadata.etag.is_empty()
            || metadata.etag == *expected
            || strip_etag_quotes(&metadata.etag) == strip_etag_quotes(expected);
        if version_matches && etag_matches {
            return Ok(());
        }
        self.read.forget(url);
        Err(Error::new(
            ErrorKind::Http,
            format!("Cached contents of file \"{url}\" do not match the version captured when it was opened"),
        ))
    }
}

/// What a handle reads its file from once it is whole: its own copy, or the download another handle of the query
/// made of it (`HTTPFileState::TryGetCachedFileHandle`, which `ReadAt` asks before each range request).
#[derive(Debug)]
struct WholeFile {
    mine: Mutex<Option<Bytes>>,
    /// the query's downloads (`HTTPState`)
    downloads: Option<std::sync::Arc<pintaildb_common::file_system::DownloadCache>>,
    /// `HTTPReadConfig::auto_fallback_to_full_download`: the setting, for a handle that may fall back (S3's may not)
    fallback: bool,
    /// what a download of the query must be for this handle to read it
    expect: CachedCheck,
}

impl WholeFile {
    /// A handle's, with the file it already has whole (a download at open), and what its reads ask of another's.
    fn new(body: Option<Bytes>, opener: &dyn FileOpener, may_fall_back: bool, expect: CachedCheck) -> Self {
        let fallback = may_fall_back
            && !opener
                .setting("auto_fallback_to_full_download")
                .is_some_and(|value| matches!(value.data(), pintaildb_common::value::ValueData::Bool(false)));
        Self {
            mine: Mutex::new(body),
            downloads: opener.download_cache(),
            fallback,
            expect,
        }
    }

    /// The whole file, if this handle or another of the query has it (`TryGetCachedFileHandle`); another's must be
    /// the version this handle reads (`ValidateCachedFile`).
    fn get(&self, url: &str) -> Result<Option<Bytes>> {
        let mut mine = self.mine.lock();
        if mine.is_none() {
            let Some(download) = self.downloads.as_ref().and_then(|downloads| downloads.find(url)) else {
                return Ok(None);
            };
            self.expect.check(url, &download.metadata)?;
            *mine = Some(download.body.clone());
        }
        Ok(mine.clone())
    }

    /// `HTTPFileSystem::ReadAtWithFallback` after a range request the server answered with another length (`response`):
    /// C++'s error where the handle may not fall back; else its warning, and the whole file, kept in the query's
    /// downloads for every handle of it (`FullDownload`). A 200 is the whole file already; another answer is
    /// downloaded by `download`. A whole file of another size than the HEAD's (`head_size`) is C++'s error.
    fn fall_back(
        &self,
        url: &str,
        response: Response,
        head_size: u64,
        params: &HttpParams,
        download: impl FnOnce() -> Result<Option<FileInfo>>,
    ) -> Result<Bytes> {
        if !self.fallback {
            return Err(Error::new(ErrorKind::Http, RANGE_NOT_SUPPORTED));
        }
        params.logger.warn(&format!(
            "Falling back to full file download for file '{url}': the server does not support HTTP range requests. \
             Performance and memory usage are potentially degraded."
        ))?;
        let fetch = || -> std::result::Result<Download, Option<Error>> {
            let mut info = if response.status == 200 {
                let now = now_micros();
                FileInfo::from_response(&response, true, now, now, params)
            } else {
                download().map_err(Some)?.ok_or(None)?
            };
            let body = info.body.take().unwrap_or_default();
            Ok(Download {
                metadata: CachedMetadata {
                    size: body.len() as u64,
                    ..info.cache_entry()
                },
                body,
            })
        };
        let download = match &self.downloads {
            Some(cache) => cache.get_or_download(url, fetch),
            None => fetch().map(std::sync::Arc::new),
        }
        .map_err(|error| error.unwrap_or_else(|| Error::new(ErrorKind::Http, RANGE_NOT_SUPPORTED)))?;
        // another handle's download, or this one's, whose answer was checked
        self.expect.check(url, &download.metadata)?;
        let downloaded = download.body.len() as u64;
        if downloaded != head_size {
            if let Some(cache) = &self.downloads {
                cache.erase(url);
            }
            return Err(Error::new(
                ErrorKind::Http,
                format!(
                    "The size reported by HEAD for '{url}' was {head_size} bytes, but the full GET downloaded \
                     {downloaded} bytes. You can try to resolve this by enabling `SET force_download=true`"
                ),
            ));
        }
        *self.mine.lock() = Some(download.body.clone());
        Ok(download.body.clone())
    }
}

/// `HTTPFileHandle`: an open `http(s)://` file.
#[derive(Debug)]
struct HttpFile {
    url: String,
    info: FileInfo,
    params: HttpParams,
    check: ReadCheck,
    /// the whole file, once a server sent it all (`CachedFileHandle` of a full download)
    whole: WholeFile,
    freshness: Freshness,
}

impl HttpFile {
    fn copy(data: &[u8], buf: &mut [u8], offset: u64) -> usize {
        let start = usize::try_from(offset).unwrap_or(usize::MAX).min(data.len());
        let count = buf.len().min(data.len() - start);
        buf[..count].copy_from_slice(&data[start..start + count]);
        count
    }
}

impl FileHandle for HttpFile {
    fn path(&self) -> &str {
        &self.url
    }

    /// `HTTPFileSystem::ReadAt`: a range request, or the whole file where the server sent it all.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        if offset >= self.info.size || buf.is_empty() {
            return Ok(0);
        }
        let len = buf
            .len()
            .min(usize::try_from(self.info.size - offset).unwrap_or(usize::MAX));
        if let Some(whole) = self.whole.get(&self.url)? {
            return Ok(Self::copy(&whole, &mut buf[..len], offset));
        }
        let end = offset.checked_add(len as u64 - 1).ok_or_else(|| {
            Error::new(
                ErrorKind::Io,
                format!("HTTP read range overflow for file \"{}\"", self.url),
            )
        })?;
        let mut headers = vec![("Range".to_string(), format!("bytes={offset}-{end}"))];
        headers.extend(self.check.headers());
        let headers = with_extra_headers(&headers, &self.params, true);
        let request_time = now_micros();
        let response = client::request(Method::Get, &self.url, &headers, &self.params)
            .map_err(|e| request_error(e, Method::Get, &self.url))?;
        self.check.check(&self.url, &response)?;
        self.freshness.apply(&response, request_time);
        match response.status {
            200 | 206 | 202 if ignored_range(&response, len) => {
                let whole = self
                    .whole
                    .fall_back(&self.url, response, self.info.size, &self.params, || {
                        download_file(&self.url, &self.params, false, Some(&self.check))
                    })?;
                Ok(Self::copy(&whole, &mut buf[..len], offset))
            }
            200 | 206 | 202 => Ok(Self::copy(&response.body, &mut buf[..len], 0)),
            _ => Err(status_error(&response, Method::Get, &self.url)),
        }
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> Result<()> {
        Err(Error::new(
            ErrorKind::NotImplemented,
            "Writing to HTTP files not implemented",
        ))
    }

    fn size(&self) -> Result<u64> {
        Ok(self.info.size)
    }

    fn last_modified(&self) -> Result<Option<i64>> {
        Ok(self.info.last_modified)
    }

    fn version_tag(&self) -> Result<String> {
        Ok(self.info.etag.clone())
    }

    fn cache_valid_until(&self) -> Option<i64> {
        self.freshness.get()
    }

    fn sync(&self) -> Result<()> {
        Err(Error::new(
            ErrorKind::NotImplemented,
            "FileSync for HTTP files not implemented",
        ))
    }

    fn truncate(&self, _len: u64) -> Result<()> {
        Err(Error::new(
            ErrorKind::NotImplemented,
            "HTTPFileSystem: Truncate is not implemented!",
        ))
    }

    fn on_disk(&self) -> bool {
        false
    }
}

impl FileSystem for HttpFileSystem {
    fn name(&self) -> &str {
        "HTTPFileSystem"
    }

    /// `HTTPFileSystem::CanHandleFile`.
    fn can_handle(&self, path: &str) -> bool {
        path.starts_with("https://") || path.starts_with("http://")
    }

    fn open(&self, path: &str, flags: OpenFlags, opener: &dyn FileOpener) -> Result<Box<dyn FileHandle>> {
        if flags.write || flags.append || flags.create || flags.create_new {
            return Err(Error::new(
                ErrorKind::NotImplemented,
                "Writing to HTTP files not implemented",
            ));
        }
        let params = Self::params_for(path, opener, &["http"])?;
        let Some((mut info, check)) = open_file_info(
            path,
            opener,
            || file_info_through_cache(path, opener, || file_info(path, &params)),
            || download_file(path, &params, false, None),
            |_| Ok(()),
        )?
        else {
            // `RequestFileInfo`: a file that is not there is the HEAD's 404
            return Err(Error::new(
                ErrorKind::Http,
                format!("HTTP HEAD error on '{path}' (HTTP 404 {})", status_message(404)),
            ));
        };
        let whole = info.body.take();
        let expect = CachedCheck::new(&check);
        let freshness = Freshness::new(&info, &params);
        Ok(Box::new(HttpFile {
            url: path.to_string(),
            check,
            info,
            params,
            whole: WholeFile::new(whole, opener, true, expect),
            freshness,
        }))
    }

    /// `HTTPFileSystem::Glob`: a URL is no pattern; with `*` in it, an error unless `allow_asterisks_in_http_paths`.
    fn glob(&self, pattern: &str, opener: &dyn FileOpener) -> Result<Vec<String>> {
        let allowed = opener
            .setting("allow_asterisks_in_http_paths")
            .and_then(|value| value.try_to_string().ok())
            .is_some_and(|value| value == "true");
        if pattern.contains('*') && !allowed {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Globs (`*`) for generic HTTP file is are not supported.\nConsider `SET allow_asterisks_in_http_paths \
                 = true;` to allow this behaviour",
            ));
        }
        Ok(vec![pattern.to_string()])
    }

    fn read_grants(
        &self,
        paths: &[String],
        _lifetime: std::time::Duration,
        look: bool,
        opener: &dyn FileOpener,
    ) -> Result<Option<Vec<pintaildb_common::file_system::ReadGrant>>> {
        Self::grants(paths, look, opener)
    }

    /// `HTTPFileSystem::FileExists`: whether it opens.
    fn file_exists(&self, path: &str, opener: &dyn FileOpener) -> Result<bool> {
        Ok(self.open(path, OpenFlags::READ, opener).is_ok())
    }

    fn directory_exists(&self, _path: &str, _opener: &dyn FileOpener) -> Result<bool> {
        Ok(false)
    }

    /// `GetStatsIfExists`: from an open with `FILE_FLAGS_NULL_IF_NOT_EXISTS`.
    fn stats(&self, path: &str, opener: &dyn FileOpener) -> Result<Option<FileStats>> {
        let params = Self::params_for(path, opener, &["http"])?;
        let info = open_file_info(
            path,
            opener,
            || file_info_through_cache(path, opener, || file_info(path, &params)),
            || download_file(path, &params, true, None),
            |_| Ok(()),
        )?;
        Ok(info.map(|(info, _)| FileStats {
            size: info.size,
            last_modified: info.last_modified,
            is_directory: false,
        }))
    }

    fn remove_file(&self, _path: &str, _opener: &dyn FileOpener) -> Result<()> {
        Err(Error::new(
            ErrorKind::NotImplemented,
            "HTTPFileSystem: RemoveFile is not implemented!",
        ))
    }

    fn create_directory(&self, _path: &str, _opener: &dyn FileOpener) -> Result<()> {
        Err(Error::new(
            ErrorKind::NotImplemented,
            "HTTPFileSystem: CreateDirectory is not implemented!",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::TestServer;
    use pintaildb_common::file_system::NoOpener;
    use std::sync::atomic::Ordering;

    /// An opener of the settings given, the others at their defaults.
    struct Settings(Vec<(&'static str, &'static str)>);

    impl FileOpener for Settings {
        fn setting(&self, name: &str) -> Option<pintaildb_common::value::Value> {
            self.0
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| pintaildb_common::value::Value::varchar(*value))
        }
    }

    /// An opener with a metadata cache, and the settings at their defaults.
    struct Cached(std::sync::Arc<pintaildb_common::file_system::MetadataCache>);

    impl FileOpener for Cached {
        fn metadata_cache(&self) -> Option<std::sync::Arc<pintaildb_common::file_system::MetadataCache>> {
            Some(self.0.clone())
        }
    }

    fn cache(mode: pintaildb_common::file_system::MetadataCacheMode) -> Cached {
        Cached(std::sync::Arc::new(pintaildb_common::file_system::MetadataCache::new(
            mode,
        )))
    }

    fn response(headers: &[(&str, &str)]) -> Response {
        Response {
            status: 200,
            headers: headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
            body: Bytes::new(),
            url: String::new(),
            reason: String::new(),
            throttled_retries: 0,
        }
    }

    #[test]
    fn freshness_follows_cache_control_expires_and_age() {
        const SEC: i64 = 1_000_000;
        // Wed, 21 Oct 2015 07:28:00 GMT
        let date = 1_445_412_480 * SEC;
        let at = |headers: &[(&str, &str)], sent: i64, answered: i64| {
            response_valid_until(&response(headers), sent, answered, &HttpParams::default())
        };
        // nothing said: no deadline
        assert_eq!(at(&[], 0, 0), None);
        assert_eq!(at(&[("Cache-Control", "public")], 0, 0), None);
        // max-age from the response, less the time the request took and `Age`
        assert_eq!(at(&[("Cache-Control", "max-age=60")], 0, 2 * SEC), Some(60 * SEC));
        assert_eq!(at(&[("cache-control", "public, MAX-AGE=\"60\"")], 0, 0), Some(60 * SEC));
        assert_eq!(
            at(&[("Cache-Control", "max-age=60"), ("Age", "10")], 0, 0),
            Some(50 * SEC)
        );
        // s-maxage wins
        assert_eq!(at(&[("Cache-Control", "max-age=60, s-maxage=5")], 0, 0), Some(5 * SEC));
        // stale, or not to be kept
        for headers in [
            &[("Cache-Control", "max-age=0")][..],
            &[("Cache-Control", "max-age=10"), ("Age", "10")],
            &[("Cache-Control", "max-age=60, max-age=10")],
            &[("Cache-Control", "max-age=-1")],
            &[("Cache-Control", "max-age=60, no-cache")],
            &[("Cache-Control", "max-age=60, no-store")],
            &[("Cache-Control", "private, max-age=60")],
            &[("Cache-Control", "max-age=60"), ("Vary", "Accept, *")],
            &[("Expires", "0")],
        ] {
            assert_eq!(at(headers, 0, 0), Some(i64::MIN), "{headers:?}");
        }
        // a Vary that names a header the request did not add of its own is fine; one it added (`extra_http_headers`)
        // prohibits reuse (`VaryProhibitsReuse`)
        let varies = response(&[("Cache-Control", "max-age=60"), ("Vary", "Accept-Encoding, x-tenant")]);
        assert_eq!(
            response_valid_until(&varies, 0, 0, &HttpParams::default()),
            Some(60 * SEC)
        );
        let tenant = HttpParams {
            extra_headers: vec![("X-Tenant".to_string(), "a".to_string())],
            ..HttpParams::default()
        };
        assert_eq!(response_valid_until(&varies, 0, 0, &tenant), Some(i64::MIN));
        let varies = response(&[("Cache-Control", "max-age=60"), ("Vary", "authorization")]);
        assert_eq!(response_valid_until(&varies, 0, 0, &tenant), Some(60 * SEC));
        let token = HttpParams {
            bearer_token: "t".to_string(),
            ..HttpParams::default()
        };
        assert_eq!(response_valid_until(&varies, 0, 0, &token), Some(i64::MIN));
        // a client that overrides what servers say has no deadline, whatever they say
        let overriding = HttpParams {
            override_response_cache_policy: true,
            ..HttpParams::default()
        };
        let stored = response(&[("Cache-Control", "no-store")]);
        assert_eq!(response_valid_until(&stored, 0, 0, &overriding), None);
        // Expires against Date, and the apparent age Date gives
        let expires = [
            ("Date", "Wed, 21 Oct 2015 07:28:00 GMT"),
            ("Expires", "Wed, 21 Oct 2015 07:29:00 GMT"),
        ];
        assert_eq!(at(&expires, date, date), Some(date + 60 * SEC));
        assert_eq!(at(&expires, date, date + 20 * SEC), Some(date + 60 * SEC));
        assert_eq!(at(&expires, date, date + 60 * SEC), Some(i64::MIN));
    }

    #[test]
    fn reads_check_the_etag_the_open_saw() {
        let server = TestServer::start();
        server.put("f.bin", data());
        let url = server.url("f.bin");
        let fs = HttpFileSystem;
        let mut buf = vec![0u8; 10];
        let file = fs.open(&url, OpenFlags::READ, &NoOpener).unwrap();
        assert_eq!(file.read_at(&mut buf, 0).unwrap(), 10);
        // the file changes: the server refuses the read's If-Match
        server
            .behaviour
            .etags
            .lock()
            .unwrap()
            .insert("/f.bin".to_string(), "\"v2\"".to_string());
        let error = file.read_at(&mut buf, 0).unwrap_err().to_string();
        assert_eq!(
            error,
            format!(
                "HTTP Error: ETag on reading file \"{url}\" changed after it was opened: the server rejected \"v1\""
            )
        );
        // a server that ignores If-Match: the answer's ETag tells
        server.behaviour.ignore_if_match.store(true, Ordering::SeqCst);
        let error = file.read_at(&mut buf, 0).unwrap_err().to_string();
        assert!(
            error.starts_with(&format!(
                "HTTP Error: ETag on reading file \"{url}\" was initially \"v1\" and now it returned \"v2\", this \
                 likely means the remote file has changed."
            )),
            "{error}"
        );
        assert!(error.ends_with("You can disable checking etags via `SET unsafe_disable_etag_checks = true;`"));
        // a new open reads the new version
        let file = fs.open(&url, OpenFlags::READ, &NoOpener).unwrap();
        assert_eq!(file.read_at(&mut buf, 0).unwrap(), 10);
        // with the check off, the old handle reads whatever is there
        server.behaviour.ignore_if_match.store(false, Ordering::SeqCst);
        let unchecked = Settings(vec![("unsafe_disable_etag_checks", "true")]);
        let file = fs.open(&url, OpenFlags::READ, &unchecked).unwrap();
        server
            .behaviour
            .etags
            .lock()
            .unwrap()
            .insert("/f.bin".to_string(), "\"v3\"".to_string());
        assert_eq!(file.read_at(&mut buf, 0).unwrap(), 10);
    }

    /// An opener of the settings given, with the downloads of one query.
    struct Query(
        Vec<(&'static str, &'static str)>,
        std::sync::Arc<pintaildb_common::file_system::DownloadCache>,
    );

    impl FileOpener for Query {
        fn setting(&self, name: &str) -> Option<pintaildb_common::value::Value> {
            Settings(self.0.clone()).setting(name)
        }
        fn download_cache(&self) -> Option<std::sync::Arc<pintaildb_common::file_system::DownloadCache>> {
            Some(self.1.clone())
        }
    }

    #[test]
    fn a_download_of_another_version_is_not_read_by_a_handle_that_opened_this_one() {
        let server = TestServer::start();
        server.put("f.bin", data());
        let url = server.url("f.bin");
        let fs = HttpFileSystem;
        let downloads = std::sync::Arc::new(pintaildb_common::file_system::DownloadCache::new());
        let query = |settings: Vec<(&'static str, &'static str)>| Query(settings, downloads.clone());
        let mut buf = vec![0u8; 10];
        // opened with a HEAD of version 1, and with the check off
        let opened = fs.open(&url, OpenFlags::READ, &query(vec![])).unwrap();
        let unchecked = fs
            .open(
                &url,
                OpenFlags::READ,
                &query(vec![("unsafe_disable_etag_checks", "true")]),
            )
            .unwrap();
        // the file changes, and another handle of the query downloads it whole
        server
            .behaviour
            .etags
            .lock()
            .unwrap()
            .insert("/f.bin".to_string(), "\"v2\"".to_string());
        let downloaded = fs
            .open(&url, OpenFlags::READ, &query(vec![("force_download", "true")]))
            .unwrap();
        assert_eq!(downloaded.version_tag().unwrap(), "\"v2\"");
        let gets = server.behaviour.gets.load(Ordering::SeqCst);
        assert_eq!(
            opened.read_at(&mut buf, 0).unwrap_err().to_string(),
            format!(
                "HTTP Error: Cached contents of file \"{url}\" do not match the version captured when it was opened"
            )
        );
        // the handle without the check reads the download, and so does one opened after it
        assert_eq!(unchecked.read_at(&mut buf, 5).unwrap(), 10);
        assert_eq!(buf, data()[5..15]);
        let later = fs.open(&url, OpenFlags::READ, &query(vec![])).unwrap();
        assert_eq!(later.read_at(&mut buf, 0).unwrap(), 10);
        assert_eq!(
            server.behaviour.gets.load(Ordering::SeqCst),
            gets,
            "every read is of the download"
        );
    }

    #[test]
    fn the_full_get_a_read_falls_back_to_asks_for_the_version_the_handle_opened() {
        let server = TestServer::start();
        server.put("f.bin", data());
        let url = server.url("f.bin");
        let fs = HttpFileSystem;
        let b = server.behaviour.clone();
        let open = || {
            let query = Query(
                vec![],
                std::sync::Arc::new(pintaildb_common::file_system::DownloadCache::new()),
            );
            fs.open(&url, OpenFlags::READ, &query).unwrap()
        };
        let mut buf = vec![0u8; 10];
        // a range answered short: the handle downloads the file whole (`ReadAtWithFallback`), asking for the ETag it
        // opened (`RunGetRequest`), and reads from the download
        let unchanged = open();
        b.short_ranges.store(true, Ordering::SeqCst);
        b.requests.lock().unwrap().clear();
        assert_eq!(unchanged.read_at(&mut buf, 5).unwrap(), 10);
        assert_eq!(buf, data()[5..15]);
        let requests = b.requests.lock().unwrap().clone();
        let full: Vec<_> = requests
            .iter()
            .filter(|(method, headers)| method == "GET" && !headers.iter().any(|(name, _)| name == "range"))
            .collect();
        assert_eq!(full.len(), 1, "{requests:?}");
        assert!(
            full[0]
                .1
                .iter()
                .any(|(name, value)| name == "if-match" && value == "\"v1\""),
            "{full:?}"
        );
        // the file changed after the open: the server refuses the full GET (412)
        b.short_ranges.store(false, Ordering::SeqCst);
        let opened = open();
        b.short_ranges.store(true, Ordering::SeqCst);
        b.etags
            .lock()
            .unwrap()
            .insert("/f.bin".to_string(), "\"v2\"".to_string());
        assert_eq!(
            opened.read_at(&mut buf, 5).unwrap_err().to_string(),
            format!(
                "HTTP Error: ETag on reading file \"{url}\" changed after it was opened: the server rejected \"v1\""
            )
        );
        // a server that does not check If-Match sends the new version, whose ETag is C++'s error
        b.etags.lock().unwrap().remove("/f.bin");
        b.short_ranges.store(false, Ordering::SeqCst);
        let opened = open();
        b.short_ranges.store(true, Ordering::SeqCst);
        b.ignore_if_match.store(true, Ordering::SeqCst);
        b.etags
            .lock()
            .unwrap()
            .insert("/f.bin".to_string(), "\"v2\"".to_string());
        let error = opened.read_at(&mut buf, 5).unwrap_err().to_string();
        assert!(
            error.starts_with(&format!(
                "HTTP Error: ETag on reading file \"{url}\" was initially \"v1\" and now it returned \"v2\""
            )),
            "{error}"
        );
    }

    #[test]
    fn only_strong_etags_are_sent_as_if_match() {
        assert!(is_strong_etag("\"abc\""));
        assert!(is_strong_etag(" \"abc-1\" "));
        assert!(!is_strong_etag("W/\"abc\""));
        assert!(!is_strong_etag("abc"));
        assert!(!is_strong_etag("\"a b\""));
        assert!(!is_strong_etag("\""));
        assert_eq!(strip_etag_quotes("\"abc\""), "abc");
        assert_eq!(strip_etag_quotes("abc"), "abc");
        // a weak ETag is not asked for, but still compared
        let check = ReadCheck::new("W/\"abc\"", &NoOpener);
        assert!(check.headers().is_empty());
        let check = ReadCheck::new("\"abc\"", &NoOpener);
        assert_eq!(check.headers(), vec![("If-Match".to_string(), "\"abc\"".to_string())]);
    }

    #[test]
    fn extra_headers_go_over_a_request_s_own() {
        let params = HttpParams {
            extra_headers: vec![
                ("X-One".to_string(), "1".to_string()),
                ("range".to_string(), "bytes=0-0".to_string()),
                ("If-Match".to_string(), "\"mine\"".to_string()),
            ],
            ..HttpParams::default()
        };
        let own = vec![
            ("Range".to_string(), "bytes=5-9".to_string()),
            ("if-match".to_string(), "\"v1\"".to_string()),
        ];
        // a ranged read: every configured header, over the request's own whatever their case
        let ranged = with_extra_headers(&own, &params, true);
        let get = |headers: &[(String, String)], name: &str| {
            headers
                .iter()
                .filter(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(get(&ranged, "range"), ["bytes=0-0"]);
        assert_eq!(get(&ranged, "if-match"), ["\"mine\""]);
        assert_eq!(get(&ranged, "x-one"), ["1"]);
        // a HEAD or a whole GET: no configured Range
        let whole = with_extra_headers(&[], &params, false);
        assert_eq!(get(&whole, "range"), Vec::<String>::new());
        assert_eq!(get(&whole, "x-one"), ["1"]);
        // the setting, then a secret's, a header at a time
        let map = |pairs: &[(&str, Option<&str>)]| {
            use pintaildb_common::types::LogicalType;
            use pintaildb_common::value::{Value, ValueData};
            let entries = pairs
                .iter()
                .map(|(key, value)| {
                    Value::struct_value(vec![
                        ("key".into(), Value::varchar(*key)),
                        (
                            "value".into(),
                            value.map_or_else(|| Value::null(LogicalType::VARCHAR), Value::varchar),
                        ),
                    ])
                })
                .collect();
            Value::new(
                LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR),
                ValueData::List(entries),
            )
            .unwrap()
        };
        let mut headers = Vec::new();
        merge_extra_headers(&mut headers, &map(&[("A", Some("1")), ("B", Some("2"))])).unwrap();
        merge_extra_headers(&mut headers, &map(&[("A", Some("3")), ("a", Some("4"))])).unwrap();
        assert_eq!(
            headers,
            [("A", "3"), ("B", "2"), ("a", "4")].map(|(k, v)| (k.to_string(), v.to_string()))
        );
        let error = merge_extra_headers(&mut headers, &map(&[("N", None)])).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("extra_http_headers value for \"N\" must not be NULL"),
            "{error}"
        );
    }

    #[test]
    fn server_certificates_are_checked_unless_verification_is_off() {
        let server = TestServer::start_tls();
        server.put("f.bin", data());
        let url = server.url("f.bin");
        let fs = HttpFileSystem;
        // the Mozilla roots do not trust the test CA
        let error = fs
            .open(&url, OpenFlags::READ, &NoOpener)
            .err()
            .expect("the open fails")
            .to_string();
        assert!(error.contains("SSL connection failed"), "{error}");
        assert!(error.contains("UnknownIssuer"), "{error}");
        // `ca_cert_file` trusts it, and only it
        let dir = std::env::temp_dir().join(format!("pintail-certs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ca = dir.join("ca.pem");
        std::fs::write(&ca, crate::test_server::TEST_CA_PEM).unwrap();
        let not_a_bundle = dir.join("readme.txt");
        std::fs::write(&not_a_bundle, "no certificates here").unwrap();
        let ca: &'static str = Box::leak(ca.to_string_lossy().into_owned().into_boxed_str());
        let not_a_bundle: &'static str = Box::leak(not_a_bundle.to_string_lossy().into_owned().into_boxed_str());
        let trusted = Settings(vec![("ca_cert_file", ca)]);
        let file = fs.open(&url, OpenFlags::READ, &trusted).unwrap();
        let mut buf = vec![0u8; 10];
        assert_eq!(file.read_at(&mut buf, 5).unwrap(), 10);
        assert_eq!(buf, data()[5..15]);
        let error = fs
            .open(&url, OpenFlags::READ, &Settings(vec![("ca_cert_file", not_a_bundle)]))
            .err()
            .expect("the open fails")
            .to_string();
        assert!(error.contains("SSL connection failed"), "{error}");
        // a connection made with one trust is not used for a request of another
        let error = fs
            .open(&url, OpenFlags::READ, &NoOpener)
            .err()
            .expect("the open fails")
            .to_string();
        assert!(error.contains("SSL connection failed"), "{error}");
        // verification off: any certificate
        let off = Settings(vec![("enable_curl_server_cert_verification", "false")]);
        assert_eq!(fs.open(&url, OpenFlags::READ, &off).unwrap().size().unwrap(), 100_000);
        // `enable_server_cert_verification` is the httplib client's, not this one's
        let httplib = Settings(vec![("enable_server_cert_verification", "false")]);
        assert!(fs.open(&url, OpenFlags::READ, &httplib).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_without_a_size_or_with_force_download_is_read_whole() {
        let server = TestServer::start();
        server.put("empty.bin", Vec::new());
        server.put("f.bin", data());
        let fs = HttpFileSystem;
        let b = &server.behaviour;
        let counts = || (b.heads.swap(0, Ordering::SeqCst), b.gets.swap(0, Ordering::SeqCst));
        // a HEAD that gives no size: the file is downloaded (and read from memory after)
        let empty = fs.open(&server.url("empty.bin"), OpenFlags::READ, &NoOpener).unwrap();
        assert_eq!(counts(), (1, 1));
        assert_eq!(empty.size().unwrap(), 0);
        assert_eq!(empty.read_at(&mut [0u8; 4], 0).unwrap(), 0);
        // `force_download`, without a download cache: a GET for each open, none for reads
        let force = Settings(vec![("force_download", "true")]);
        let file = fs.open(&server.url("f.bin"), OpenFlags::READ, &force).unwrap();
        fs.open(&server.url("f.bin"), OpenFlags::READ, &force).unwrap();
        assert_eq!(counts(), (0, 2));
        assert_eq!(file.size().unwrap(), 100_000);
        assert_eq!(file.version_tag().unwrap(), "\"v1\"");
        let mut buf = vec![0u8; 10];
        assert_eq!(file.read_at(&mut buf, 99_995).unwrap(), 5);
        assert_eq!(buf[..5], data()[99_995..]);
        assert_eq!(counts(), (0, 0));
        // `force_download_threshold`: the size the HEAD gave decides
        let small = Settings(vec![("force_download_threshold", "100001")]);
        fs.open(&server.url("f.bin"), OpenFlags::READ, &small).unwrap();
        assert_eq!(counts(), (1, 1));
        let large = Settings(vec![("force_download_threshold", "100000")]);
        fs.open(&server.url("f.bin"), OpenFlags::READ, &large).unwrap();
        assert_eq!(counts(), (1, 0));
    }

    #[test]
    fn an_open_finds_what_the_cache_has() {
        use pintaildb_common::file_system::MetadataCacheMode;
        let server = TestServer::start();
        server.put("f.bin", data());
        let url = server.url("f.bin");
        let fs = HttpFileSystem;
        let heads = || server.behaviour.heads.load(Ordering::SeqCst);
        // without a cache, each open asks
        fs.open(&url, OpenFlags::READ, &NoOpener).unwrap();
        fs.stats(&url, &NoOpener).unwrap();
        assert_eq!(heads(), 2);
        // a query's cache: once, and the answer is the same
        let query = cache(MetadataCacheMode::QueryLocal);
        let file = fs.open(&url, OpenFlags::READ, &query).unwrap();
        let again = fs.open(&url, OpenFlags::READ, &query).unwrap();
        assert_eq!(heads(), 3);
        assert_eq!(again.size().unwrap(), 100_000);
        assert_eq!(again.version_tag().unwrap(), file.version_tag().unwrap());
        assert_eq!(again.last_modified().unwrap(), file.last_modified().unwrap());
        let stats = fs.stats(&url, &query).unwrap().unwrap();
        assert_eq!(stats.size, 100_000);
        assert_eq!(heads(), 3);
        let mut buf = vec![0u8; 10];
        assert_eq!(again.read_at(&mut buf, 10).unwrap(), 10);
        assert_eq!(buf, data()[10..20]);
        // a missing file is not kept
        let missing = server.url("none.bin");
        assert!(fs.stats(&missing, &query).unwrap().is_none());
        assert!(fs.stats(&missing, &query).unwrap().is_none());
        assert_eq!(heads(), 5);
        // what the server says is not to be kept: a query's cache asks each time, the database's keeps it anyway
        *server.behaviour.cache_control.lock().unwrap() = Some("no-store".to_string());
        let query = cache(MetadataCacheMode::QueryLocal);
        fs.open(&url, OpenFlags::READ, &query).unwrap();
        fs.open(&url, OpenFlags::READ, &query).unwrap();
        assert_eq!(heads(), 7);
        let global = cache(MetadataCacheMode::Global);
        fs.open(&url, OpenFlags::READ, &global).unwrap();
        fs.open(&url, OpenFlags::READ, &global).unwrap();
        assert_eq!(heads(), 8);
    }

    fn data() -> Vec<u8> {
        (0..100_000u32).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn opens_with_head_and_reads_ranges() {
        let server = TestServer::start();
        server.put("f.bin", data());
        let fs = HttpFileSystem;
        assert!(fs.can_handle(&server.url("f.bin")));
        assert!(!fs.can_handle("/tmp/f.bin"));
        let file = fs.open(&server.url("f.bin"), OpenFlags::READ, &NoOpener).unwrap();
        assert_eq!(file.size().unwrap(), 100_000);
        assert_eq!(file.version_tag().unwrap(), "\"v1\"");
        assert_eq!(file.last_modified().unwrap(), Some(1_445_412_480_000_000));
        let mut buf = vec![0u8; 1000];
        assert_eq!(file.read_at(&mut buf, 5000).unwrap(), 1000);
        assert_eq!(buf, data()[5000..6000]);
        // at the end: as many as there are
        assert_eq!(file.read_at(&mut buf, 99_500).unwrap(), 500);
        assert_eq!(&buf[..500], &data()[99_500..]);
        assert_eq!(file.read_at(&mut buf, 100_000).unwrap(), 0);
        assert_eq!(server.behaviour.heads.load(Ordering::SeqCst), 1);
        assert_eq!(server.behaviour.gets.load(Ordering::SeqCst), 2);
        assert_eq!(server.behaviour.body_bytes.load(Ordering::SeqCst), 1500);
        assert!(!file.on_disk());
        assert!(file.write_at(b"x", 0).is_err());
    }

    #[test]
    fn a_missing_file_is_the_head_s_404() {
        let server = TestServer::start();
        let fs = HttpFileSystem;
        let url = server.url("none.parquet");
        let error = fs.open(&url, OpenFlags::READ, &NoOpener).err().unwrap();
        assert_eq!(
            error.to_string(),
            format!("HTTP Error: HTTP HEAD error on '{url}' (HTTP 404 Not Found)")
        );
        assert!(!fs.file_exists(&url, &NoOpener).unwrap());
        assert_eq!(fs.stats(&url, &NoOpener).unwrap(), None);
    }

    #[test]
    fn a_server_that_refuses_head_is_asked_for_a_range() {
        let server = TestServer::start();
        server.put("f.bin", data());
        server.behaviour.refuse_head.store(true, Ordering::SeqCst);
        let file = HttpFileSystem
            .open(&server.url("f.bin"), OpenFlags::READ, &NoOpener)
            .unwrap();
        assert_eq!(file.size().unwrap(), 100_000);
        let stats = HttpFileSystem.stats(&server.url("f.bin"), &NoOpener).unwrap().unwrap();
        assert_eq!((stats.size, stats.is_directory), (100_000, false));
    }

    /// A server that asks for fewer requests gets no GETs after the HEADs, which would double the wait for the error;
    /// one that refuses HEAD itself does.
    #[test]
    fn a_throttled_head_is_the_answer() {
        let server = TestServer::start();
        server.put("f.bin", data());
        let b = &server.behaviour;
        let quick = Settings(vec![("http_retry_wait_ms", "1"), ("http_retry_backoff", "1")]);
        // what opening gives with `left` HEADs answered so, and how many HEADs and GETs that took
        let open = |status: &'static str, headers: &'static str, left: usize| {
            *b.refuse_heads.lock().unwrap() = Some((status, headers, left));
            b.heads.store(0, Ordering::SeqCst);
            b.gets.store(0, Ordering::SeqCst);
            let opened = HttpFileSystem.open(&server.url("f.bin"), OpenFlags::READ, &quick);
            let opened = opened.map(|file| file.size().unwrap()).map_err(|e| e.to_string());
            *b.refuse_heads.lock().unwrap() = None;
            (opened, b.heads.load(Ordering::SeqCst), b.gets.load(Ordering::SeqCst))
        };
        for status in ["429 Too Many Requests", "503 Service Unavailable"] {
            // for ever: the first try, three retries and five more
            let (opened, heads, gets) = open(status, "", usize::MAX);
            let error = opened.unwrap_err();
            let url = server.url("f.bin");
            assert!(
                error.contains(&format!(
                    "HTTP HEAD error on '{url}' (HTTP {status}) The server asked for fewer requests: "
                )),
                "{error}"
            );
            assert_eq!((heads, gets), (9, 0), "{status}");
            // a few times
            assert_eq!(open(status, "", 3), (Ok(100_000), 4, 0), "{status}");
        }
        let none = Settings(vec![("http_retries", "0")]);
        *b.refuse_heads.lock().unwrap() = Some(("429 Too Many Requests", "Retry-After: 20\r\n", 1));
        let error = HttpFileSystem
            .open(&server.url("f.bin"), OpenFlags::READ, &none)
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains(" asked for fewer requests, and to wait 20 s: "),
            "{error}"
        );
        for status in ["403 Forbidden", "405 Method Not Allowed", "501 Not Implemented"] {
            let (opened, _, gets) = open(status, "", usize::MAX);
            assert_eq!((opened, gets), (Ok(100_000), 1), "{status}");
        }
    }

    #[test]
    fn a_server_that_ignores_ranges_sends_the_file_once() {
        let server = TestServer::start();
        server.put("f.bin", data());
        server.behaviour.ignore_ranges.store(true, Ordering::SeqCst);
        let file = HttpFileSystem
            .open(&server.url("f.bin"), OpenFlags::READ, &NoOpener)
            .unwrap();
        let mut buf = vec![0u8; 10];
        for offset in [0, 50_000, 99_990] {
            assert_eq!(file.read_at(&mut buf, offset).unwrap(), 10);
            assert_eq!(buf, data()[offset as usize..offset as usize + 10]);
        }
        assert_eq!(server.behaviour.gets.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn failures_that_may_pass_are_retried_as_http_retries_says() {
        let server = TestServer::start();
        server.put("f.bin", data());
        let quick = Settings(vec![
            ("http_retry_wait_ms", "1"),
            ("http_retry_backoff", "1"),
            ("http_retries", "3"),
        ]);
        server.behaviour.fail_next.store(3, Ordering::SeqCst);
        let file = HttpFileSystem
            .open(&server.url("f.bin"), OpenFlags::READ, &quick)
            .unwrap();
        assert_eq!(file.size().unwrap(), 100_000);
        // HEAD fails nine times: the first try, three retries and five more, as a 503 asks for fewer requests
        server.behaviour.fail_next.store(9, Ordering::SeqCst);
        let error = HttpFileSystem
            .open(&server.url("f.bin"), OpenFlags::READ, &quick)
            .err()
            .unwrap();
        assert_eq!(
            error.to_string(),
            format!(
                "HTTP Error: HTTP HEAD error on '{}' (HTTP 503 Service Unavailable) The server asked for fewer requests: \
                 the setting http_retries says how often they are sent again.",
                server.url("f.bin")
            )
        );
        let none = Settings(vec![("http_retries", "0")]);
        // without retries, one failure is enough
        server.behaviour.fail_next.store(1, Ordering::SeqCst);
        assert!(
            HttpFileSystem
                .open(&server.url("f.bin"), OpenFlags::READ, &none)
                .is_err()
        );
        assert!(
            HttpFileSystem
                .open(&server.url("f.bin"), OpenFlags::READ, &none)
                .is_ok()
        );
    }

    #[test]
    fn a_closed_port_is_a_connection_error() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let url = format!("http://127.0.0.1:{port}/f");
        let settings = Settings(vec![("http_retries", "0")]);
        let error = HttpFileSystem.open(&url, OpenFlags::READ, &settings).err().unwrap();
        assert!(
            error.to_string().contains(&format!("error for HTTP HEAD to '{url}'")),
            "{error}"
        );
    }

    #[test]
    fn globs_need_allow_asterisks_in_http_paths() {
        let error = HttpFileSystem.glob("http://x/*.parquet", &NoOpener).err().unwrap();
        assert!(
            error
                .to_string()
                .contains("Globs (`*`) for generic HTTP file is are not supported")
        );
        let allow = Settings(vec![("allow_asterisks_in_http_paths", "true")]);
        assert_eq!(
            HttpFileSystem.glob("http://x/*.parquet", &allow).unwrap(),
            vec!["http://x/*.parquet".to_string()]
        );
        assert_eq!(
            HttpFileSystem.glob("http://x/a.csv", &NoOpener).unwrap(),
            vec!["http://x/a.csv"]
        );
    }
}
