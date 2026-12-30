// Ported from cpp-baseline-httpfs/src/s3/s3fs.cpp, s3_request.cpp (`S3FileSystem::HeadRequest`, `GetRangeRequest`,
// `S3RequestExecutor::Run`'s region correction, `S3RequestUtil::GetError`) and s3_list.cpp (`S3GlobResult`,
// `AWSListObjectV2`), s3_delete.cpp (`RemoveFile`, `RemoveFiles`), at the commit ../cpp-baseline pins (.github/config/extensions/httpfs.cmake) @ rust-port-baseline
//
//! [`S3FileSystem`]: `s3://`, `s3a://`, `s3n://`, `gcs://`, `gs://` and `r2://` files.
//! Each request is signed with the credentials of the best secret for the path, or the `s3_*` settings, or the
//! environment (`AWS_ACCESS_KEY_ID`, ...), and is sent to the endpoint those name. A file is opened with a HEAD request
//! (a ranged GET where HEAD fails other than with 404) and read with range requests. A glob lists the bucket from the
//! pattern's prefix up to its first wildcard (`ListObjectsV2`) and matches the keys a path segment at a time, `**`
//! spanning segments. A request S3 answers with another region (301 or 400 naming it) is sent once more there.
//! One it redirects to another server is signed anew for that, where it is S3's own ([`RedirectTarget`]), and refused
//! elsewhere.
//! A file opened for writing is uploaded as it is written ([`upload`]): one PUT, or a multipart upload that closing
//! the file completes and dropping it unclosed aborts. `remove_file` is a DELETE, and `remove_files` bulk deletes
//! (`POST ?delete`, a bucket and its credentials at a time).
//!
//! Object versions are kept as [`version`] says: S3's with `s3_version_id_pinning`, GCS generations always.
//!
//! With `s3_enable_deprecated_url_parameters` (off by default, as in C++), a URL's query holds parameters that
//! override the secret and settings (`?s3_region=...`) or choose a version, and a glob passes it on to what it finds.
//!
//! Schemes in `s3_url_scheme_aliases` (`oss://`, ...) are served as plain S3, which [`S3FileSystem`] learns from
//! [`FileSystem::apply_settings`].
//!
//! A glob lists as [`glob`] says: flat, or by directory, several at once, where the first page is dense.
//!
//! What S3 says to retry is retried as C++ does: the client retries a 400 `RequestTimeout`, a 429 and a 5xx for the
//! idempotent requests (`retry_timeout`), and completing a multipart upload is sent again on a retryable answer
//! (`retry_received_response`).

pub mod auth;
pub mod endpoint;
mod glob;
pub mod upload;
pub mod url;
mod version;
pub mod xml;

use crate::client::{self, HttpParams, Method, Redirects, RequestError, Response};
use crate::retry::{self, Retries};
use crate::{
    FileInfo, HttpFileSystem, ReadCheck, file_info_through_cache, open_file_info, opener_flag, status_message,
};
use auth::AuthParams;
use bytes::Bytes;
use parking_lot::Mutex;
use pintaildb_common::file_system::metadata_cache::now_micros;
use pintaildb_common::file_system::{
    FileHandle, FileOpener, FileStats, FileSystem, FoundFiles, GlobFiles, OpenFlags, ReadGrant,
};
use pintaildb_common::{Error, ErrorKind, Result, interrupt};
use std::time::Instant;
use url::{ParsedUrl, RedirectTarget};

/// `S3RequestTarget`: what a request is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operation {
    /// HEAD of an object (`checking`)
    Head,
    /// GET of an object (`reading`)
    Get,
    /// GET of the bucket (`listing`)
    List,
    /// PUT of a whole object
    Put,
    /// DELETE of an object
    Delete,
    /// POST `?uploads` of an object
    CreateMultipart,
    /// PUT of a part
    UploadPart,
    /// POST `?uploadId` with the parts
    CompleteMultipart,
    /// DELETE `?uploadId`
    AbortMultipart,
    /// POST `?delete` of the bucket, with the keys (`DELETE_OBJECTS`)
    DeleteObjects,
}

impl Operation {
    fn method(self) -> Method {
        match self {
            Self::Head => Method::Head,
            Self::Get | Self::List => Method::Get,
            Self::Put | Self::UploadPart => Method::Put,
            Self::CreateMultipart | Self::CompleteMultipart | Self::DeleteObjects => Method::Post,
            Self::Delete | Self::AbortMultipart => Method::Delete,
        }
    }

    /// `S3RequestOperationInfo::retry_received_response`.
    fn retries_received_response(self) -> bool {
        self == Self::CompleteMultipart
    }

    /// `S3RequestOperationInfo::description`.
    fn description(self) -> &'static str {
        match self {
            Self::Head => "checking",
            Self::Get => "reading",
            Self::List => "listing",
            Self::Put | Self::UploadPart => "uploading to",
            Self::Delete => "deleting",
            Self::CreateMultipart => "initializing multipart upload for",
            Self::CompleteMultipart => "completing multipart upload for",
            Self::AbortMultipart => "aborting multipart upload for",
            Self::DeleteObjects => "bulk-deleting from",
        }
    }

    /// `uses_kms_headers`: the requests that create an object.
    fn uses_kms(self) -> bool {
        matches!(self, Self::Put | Self::CreateMultipart)
    }

    /// `uses_sse_customer_headers`: the requests of an object's contents, not listings or deletes.
    fn uses_sse_customer(self) -> bool {
        matches!(
            self,
            Self::Head | Self::Get | Self::Put | Self::CreateMultipart | Self::UploadPart | Self::CompleteMultipart
        )
    }
}

/// `S3RequestUtil::GetError`: a response whose status is not what the request needed, with what S3 said of it.
fn status_error(params: &AuthParams, response: &Response, operation: Operation, display_url: &str) -> Error {
    let mut extra = xml::error_details(&String::from_utf8_lossy(&response.body));
    if response.status == 400 {
        extra += &params.bad_request_error();
    }
    if response.status == 401 || response.status == 403 {
        extra += &params.auth_error();
    }
    extra += &retry::throttled_hint(response);
    if !params.url_parameters && !params.compatibility_mode && display_url.contains('?') {
        extra += auth::legacy_url_hint();
    }
    let display_url = url::display_url(display_url, params);
    Error::new(
        ErrorKind::Http,
        format!(
            "HTTP {} error {} '{display_url}' (HTTP {} {}){extra}",
            operation.method().name(),
            operation.description(),
            response.status,
            status_message(response.status)
        ),
    )
    .with_status(response.status)
}

/// The error of a request that got no response.
fn request_error(error: RequestError, method: Method, display_url: &str) -> Error {
    // a query that was stopped says so
    if let Err(stopped) = pintaildb_common::interrupt::check() {
        return stopped;
    }
    Error::new(
        ErrorKind::Io,
        format!("{} error for HTTP {} to '{display_url}'", error.0, method.name()),
    )
}

/// `GetRegionRedirect`: the region a 301 or 400 names (its `x-amz-bucket-region`, or its error body's `Region`), if
/// it is not the one the request was signed for.
fn region_redirect(response: &Response, params: &AuthParams) -> Option<String> {
    if response.status != 301 && response.status != 400 {
        return None;
    }
    let region = match response.header("x-amz-bucket-region") {
        Some(region) if !region.is_empty() => region.to_string(),
        _ => xml::parse_error(&String::from_utf8_lossy(&response.body))?.region,
    };
    (!region.is_empty() && region != params.region).then_some(region)
}

/// How often a request is signed anew for where S3 redirects it.
const MAX_REDIRECTS: usize = 5;

/// Where a page of a listing starts: where the page that gave the token ended (the start for an empty one), or after a
/// key.
#[derive(Debug, Clone, Copy)]
enum ListFrom<'a> {
    Token(&'a str),
    After(&'a str),
}

/// A client's requests of one S3 path: its parameters, which a region S3 names corrects for the requests after, and
/// a refresh of its secret corrects after S3 refuses the credentials.
#[derive(Debug)]
struct Requester {
    params: Mutex<AuthParams>,
    /// `region_redirected`: whether `params` has the region S3 named (or the metadata cache said S3 named), which a
    /// refreshed secret keeps and the files a glob finds, or the metadata cache, are given
    redirected: std::sync::atomic::AtomicBool,
    http: HttpParams,
    refresh: Option<Refresh>,
    /// `s3_version_id_pinning`
    pinning: bool,
}

/// `IsAuthRefreshStatus`: S3 refused the credentials (401 or 403), or answered 400 with an error code that says the
/// session token is stale (`IsAuthRefreshErrorBody`).
fn is_auth_refresh_status(response: &client::Response) -> bool {
    match response.status {
        401 | 403 => true,
        400 => xml::parse_error(&String::from_utf8_lossy(&response.body)).is_some_and(|error| {
            matches!(
                error.code.as_str(),
                "ExpiredToken" | "InvalidToken" | "TokenRefreshRequired"
            )
        }),
        _ => false,
    }
}

/// `TryRefreshS3AuthMaterial`: what refreshes the secret of a requester's path, and the settings the path was resolved
/// with, which the refreshed secret is read with.
struct Refresh {
    refresher: pintaildb_common::file_system::SecretRefresher,
    settings: Settings,
}

impl std::fmt::Debug for Refresh {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Refresh").field("settings", &self.settings).finish()
    }
}

/// The httpfs settings of a client, as they were.
#[derive(Debug)]
struct Settings(Vec<(&'static str, pintaildb_common::value::Value)>);

impl FileOpener for Settings {
    fn setting(&self, name: &str) -> Option<pintaildb_common::value::Value> {
        self.0
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    }
}

/// `S3RequestUtil::IsRetryableReceivedResponse`: a 429 or 5xx, or an error document (even with a 200) whose code says
/// S3 may do it on another try.
fn is_retryable_received_response(response: &Response) -> bool {
    if response.status == 429 || (500..600).contains(&response.status) {
        return true;
    }
    xml::parse_error(&String::from_utf8_lossy(&response.body)).is_some_and(|error| {
        matches!(
            error.code.as_str(),
            "InternalError"
                | "OperationAborted"
                | "SlowDown"
                | "ServiceUnavailable"
                | "TooManyRequests"
                | "RequestTimeout"
        )
    })
}

impl Requester {
    fn new(path: &str, opener: &dyn FileOpener) -> Result<Self> {
        // `S3RequestExecutor::CredentialRefreshEnabled`
        let refresh_enabled = !opener
            .setting("httpfs_enable_credential_refresh")
            .is_some_and(|value| matches!(value.data(), pintaildb_common::value::ValueData::Bool(false)));
        let refresh = refresh_enabled
            .then(|| opener.secret_refresher())
            .flatten()
            .map(|refresher| Refresh {
                refresher,
                settings: Settings(
                    crate::SETTINGS
                        .iter()
                        .filter_map(|setting| Some((setting.name, opener.setting(setting.name)?)))
                        .collect(),
                ),
            });
        let params = AuthParams::resolve(path, opener)?;
        let http = HttpFileSystem::params_for(path, opener, &auth::SECRET_TYPES)?;
        auth::check_configured_headers(&http.extra_headers, params.route.provider)?;
        Ok(Self {
            params: Mutex::new(params),
            redirected: std::sync::atomic::AtomicBool::new(false),
            http,
            refresh,
            pinning: opener_flag(opener, "s3_version_id_pinning"),
        })
    }

    /// `TryRefreshS3AuthMaterial` after S3 refused `params`: the parameters of the refreshed secret, in the region
    /// `params` has if S3 named it; `None` if nothing was refreshed or nothing changed.
    fn refreshed_params(&self, url: &str, params: &AuthParams, keep_region: bool) -> Result<Option<AuthParams>> {
        let Some(refresh) = &self.refresh else {
            return Ok(None);
        };
        let Some(secret) = (refresh.refresher)(url, &auth::SECRET_TYPES)? else {
            return Ok(None);
        };
        let mut refreshed = AuthParams::resolve_with_secret(url, Some(secret), &refresh.settings)?;
        if keep_region && refreshed.region != params.region {
            refreshed = refreshed.with_region(&params.region)?;
        }
        Ok((refreshed != *params).then_some(refreshed))
    }

    fn params(&self) -> AuthParams {
        self.params.lock().clone()
    }

    /// `SetSessionRegion`: the requests after this go to `region`; the region they went to before, `None` if they
    /// already went there (another thread's request was corrected first).
    fn set_region(&self, region: &str) -> Result<Option<String>> {
        let previous = {
            let mut params = self.params.lock();
            if params.region == region {
                return Ok(None);
            }
            let previous = params.region.clone();
            *params = params.with_region(region)?;
            previous
        };
        self.redirected.store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(Some(previous))
    }

    /// `S3RequestExecutor::RunHandle` and `ListFilesExtended`'s region correction: the region S3 named for `url`, and
    /// C++'s warning of it for a file's HEAD and GETs and a glob's listings (other requests warn of nothing).
    fn correct_region(&self, url: &str, operation: Operation, region: &str) -> Result<()> {
        let Some(previous) = self.set_region(region)? else {
            return Ok(());
        };
        let what = match operation {
            Operation::Head | Operation::Get => "Read S3 file",
            Operation::List => "Ran S3 glob",
            _ => return Ok(()),
        };
        let display = url::display_url(url, &self.params()).to_string();
        self.http.logger.warn(&format!(
            "{what} \"{display}\" from incorrect region \"{previous}\" - retrying with updated region \"{region}\".\n\
             Consider setting the S3 region to this explicitly to avoid extra round-trips."
        ))
    }

    /// The region S3 redirected the requests to, if it did (`region_redirected`): what a glob gives the files it
    /// finds and a HEAD puts in the metadata cache (`properties["s3_region"]`).
    fn redirected_region(&self) -> Option<String> {
        self.redirected
            .load(std::sync::atomic::Ordering::Relaxed)
            .then(|| self.params.lock().region.clone())
    }

    /// `S3FileHandle::InitializeFromCacheEntry` (and a glob's `ExtendedOpenFileInfo`): the region the metadata cache
    /// says S3 redirected requests of `path` to, which they start in.
    fn start_in_cached_region(&self, path: &str, opener: &dyn FileOpener) -> Result<()> {
        let region = opener
            .metadata_cache()
            .and_then(|cache| cache.find(path, now_micros()))
            .and_then(|entry| entry.region);
        if let Some(region) = region {
            self.set_region(&region)?;
        }
        Ok(())
    }

    /// `S3RequestExecutor::Run`: `operation` of the S3 URL `url`, signed, sent once more in the region S3 names.
    fn send(
        &self,
        url: &str,
        operation: Operation,
        query: &[(&str, &str)],
        extra: &[(String, String)],
    ) -> Result<Response> {
        self.try_send(url, operation, query, extra, Bytes::new())?
            .map_err(|error| {
                let display = if operation == Operation::List {
                    url.trim_end_matches('/')
                } else {
                    url
                };
                request_error(error, operation.method(), display)
            })
    }

    /// [`Requester::send`] with a body (PUT and POST, sent as `application/octet-stream`), and a request that got no
    /// answer kept apart, for uploads to tell what became of it.
    ///
    /// An operation that C++ retries on what S3 answered (`retry_received_response`: completing a multipart upload)
    /// is sent again while the answer is one to retry (`IsRetryableReceivedResponse`), up to `http_retries` times,
    /// waiting as the client does between tries. Other requests are retried by the client.
    fn try_send(
        &self,
        url: &str,
        operation: Operation,
        query: &[(&str, &str)],
        extra: &[(String, String)],
        body: Bytes,
    ) -> Result<std::result::Result<Response, RequestError>> {
        let mut retries = Retries::default();
        loop {
            let result = self.try_send_once(url, operation, query, extra, body.clone())?;
            let retry = operation.retries_received_response()
                && matches!(&result, Ok(response) if is_retryable_received_response(response));
            let throttled_by = result.as_ref().ok().filter(|response| retry::is_throttled(response));
            let wait = if retry && interrupt::check().is_ok() {
                retries.next_wait(&self.http, throttled_by)
            } else {
                None
            };
            let Some(wait) = wait else {
                return Ok(result);
            };
            if let Some(stats) = &self.http.stats.0 {
                stats.retries.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            let until = Instant::now() + wait;
            while let Some(left) = until.checked_duration_since(Instant::now())
                && !left.is_zero()
            {
                std::thread::sleep(left.min(client::STOP_CHECK));
                if interrupt::check().is_err() {
                    return Ok(result);
                }
            }
        }
    }

    /// [`Requester::try_send`], one try (with the region S3 names, once).
    fn try_send_once(
        &self,
        url: &str,
        operation: Operation,
        query: &[(&str, &str)],
        extra: &[(String, String)],
        body: Bytes,
    ) -> Result<std::result::Result<Response, RequestError>> {
        let method = operation.method();
        let payload_hash = auth::payload_hash(&body);
        let (content_type, content_md5) = match operation {
            Operation::DeleteObjects => ("application/xml", auth::content_md5(&body)),
            _ if matches!(method, Method::Put | Method::Post) => ("application/octet-stream", String::new()),
            _ => ("", String::new()),
        };
        let mut corrected = false;
        let mut refreshed = false;
        // where S3 redirected the request to, and how often it did
        let mut moved: Option<RedirectTarget> = None;
        let mut moves = 0;
        loop {
            let params = self.params();
            let parsed = ParsedUrl::parse(url, &params)?;
            // the version the URL chose: its HEAD and GETs ask for it, and nothing else may be done to it
            let chosen;
            let query = match &parsed.object_version {
                Some(version) if matches!(operation, Operation::Head | Operation::Get) => {
                    chosen = [version::query_parameter(version)];
                    &chosen[..]
                }
                Some(version) => {
                    return Err(Error::new(
                        ErrorKind::NotImplemented,
                        format!("{} is only supported for reading", version::parameter_name(version)),
                    ));
                }
                None => query,
            };
            let query = url::query(query);
            let (http_url, path) = match operation {
                Operation::List | Operation::DeleteObjects => (parsed.bucket_url(&query), &parsed.encoded_bucket_path),
                _ => (parsed.object_url(&query), &parsed.encoded_path),
            };
            let (http_url, host, path, query) = match &moved {
                Some(target) => (target.url(), &target.host, &target.path, &target.query),
                None => (http_url, &parsed.host, path, &query),
            };
            let mut headers = auth::create_headers(
                &params,
                &auth::Request {
                    payload_hash: &payload_hash,
                    content_type,
                    content_md5: &content_md5,
                    kms: operation.uses_kms(),
                    sse_customer: operation.uses_sse_customer(),
                    configured: &self.http.extra_headers,
                    ..auth::Request::new(method.name(), host, path, query)
                },
            );
            headers.extend_from_slice(extra);
            // what is signed, or has a token, goes nowhere that this did not check
            let http = HttpParams {
                redirects: if params.sends_credentials() {
                    Redirects::Return
                } else {
                    Redirects::Follow
                },
                ..self.http.clone()
            };
            let response = match client::request_with_body(method, &http_url, &headers, body.clone(), &http) {
                Ok(response) => response,
                Err(error) => return Ok(Err(error)),
            };
            if !corrected && let Some(region) = region_redirect(&response, &params) {
                self.correct_region(url, operation, &region)?;
                corrected = true;
                moved = None;
                continue;
            }
            if http.redirects == Redirects::Return
                && let Some(location) = client::redirected_to(&response)
            {
                let target = RedirectTarget::of(&location, &parsed.bucket, &params).filter(|_| moves < MAX_REDIRECTS);
                let Some(target) = target else {
                    return Err(Error::new(
                        ErrorKind::Http,
                        format!(
                            "The store redirected HTTP {} of '{}' to {}, and the credentials for the store are not sent \
                             there. If the bucket is there, name that server as the ENDPOINT of the secret",
                            method.name(),
                            url::display_url(url, &params),
                            client::origin(&location)
                        ),
                    )
                    .with_status(response.status));
                };
                moved = Some(target);
                moves += 1;
                continue;
            }
            let keep_region = corrected || self.redirected.load(std::sync::atomic::Ordering::Relaxed);
            if is_auth_refresh_status(&response)
                && !refreshed
                && let Some(params) = self.refreshed_params(url, &params, keep_region)?
            {
                *self.params.lock() = params;
                refreshed = true;
                moved = None;
                continue;
            }
            return Ok(Ok(response));
        }
    }

    /// `HTTPFileHandle::RequestFileInfo` and `RetryFileInfoWithRange` of an S3 file: what S3 says of `url`, `None`
    /// when it has no such object and `missing_is_none`.
    fn file_info(&self, url: &str, missing_is_none: bool) -> Result<Option<FileInfo>> {
        let request_time = now_micros();
        let head = self.send(url, Operation::Head, &[], &[])?;
        let response_time = now_micros();
        if head.status == 200 {
            return Ok(Some(self.with_version(
                FileInfo::from_response(&head, false, request_time, response_time, &self.http),
                &head,
            )?));
        }
        if head.status == 404 && missing_is_none {
            return Ok(None);
        }
        // one that asks for fewer requests was asked often enough by now, and a GET would be as many again
        if head.status == 404 || head.status == 301 || retry::is_throttled(&head) {
            return Err(status_error(&self.params(), &head, Operation::Head, url));
        }
        let range = [("Range".to_string(), "bytes=0-1".to_string())];
        let request_time = now_micros();
        let get = self.send(url, Operation::Get, &[], &range)?;
        let response_time = now_micros();
        let info = match get.status {
            206 | 202 => FileInfo::from_response(&get, false, request_time, response_time, &self.http),
            200 => FileInfo::from_response(&get, true, request_time, response_time, &self.http),
            404 if missing_is_none => return Ok(None),
            _ => return Err(status_error(&self.params(), &get, Operation::Get, url)),
        };
        Ok(Some(self.with_version(info, &get)?))
    }

    /// `ReadFileInfo`'s `object_version`: `info` with the version `response` says it is of, where it is kept.
    fn with_version(&self, mut info: FileInfo, response: &Response) -> Result<FileInfo> {
        info.object_version = version::handle_version(self.params().route.provider, response, self.pinning)?;
        // `GetCacheEntry`'s `s3_region`
        info.region = self.redirected_region();
        Ok(info)
    }

    /// `HTTPFileSystem::FullDownload` of an S3 object: a GET without a range, of the version `version` reads;
    /// `None` for a 404 where `missing_is_none`.
    fn download(&self, url: &str, missing_is_none: bool, version: &version::VersionRead) -> Result<Option<FileInfo>> {
        let request_time = now_micros();
        let response = self.send(url, Operation::Get, &version.query(), &version.headers())?;
        let response_time = now_micros();
        if response.status == 404 && missing_is_none {
            return Ok(None);
        }
        version.check(url, self.params().route.provider, &response)?;
        if response.status != 200 {
            return Err(status_error(&self.params(), &response, Operation::Get, url));
        }
        let mut info = self.with_version(
            FileInfo::from_response(&response, true, request_time, response_time, &self.http),
            &response,
        )?;
        if info.object_version.is_none() {
            info.object_version = version.implied_version();
        }
        Ok(Some(info))
    }

    /// `AWSListObjectV2::Request`: a page of the keys under `prefix` (by default the key of `url`), flat or by
    /// directory (`delimiter=/`, which gives the directories as common prefixes), with how often S3 throttled it. A
    /// failure keeps the status S3 answered with, if any.
    fn list_page(
        &self,
        url: &str,
        prefix: Option<&str>,
        from: ListFrom<'_>,
        hierarchical: bool,
    ) -> std::result::Result<(xml::Listing, u32), (Error, Option<u16>)> {
        let key;
        let prefix = match prefix {
            Some(prefix) => prefix,
            None => {
                key = ParsedUrl::parse(url, &self.params())
                    .map_err(|error| (error, None))?
                    .key;
                &key
            }
        };
        let mut query = vec![("encoding-type", "url"), ("list-type", "2"), ("prefix", prefix)];
        match from {
            ListFrom::Token("") => {}
            ListFrom::Token(token) => query.push(("continuation-token", token)),
            ListFrom::After(key) => query.push(("start-after", key)),
        }
        if hierarchical {
            query.push(("delimiter", "/"));
        }
        let response = self
            .send(url, Operation::List, &query, &[])
            .map_err(|error| (error, None))?;
        if response.status != 200 {
            let error = status_error(&self.params(), &response, Operation::List, url);
            return Err((error, Some(response.status)));
        }
        let listing = xml::parse_listing(&String::from_utf8_lossy(&response.body)).ok_or_else(|| {
            (
                Error::new(ErrorKind::Io, format!("Malformed S3 list response for \"{url}\"")),
                None,
            )
        })?;
        Ok((listing, response.throttled_retries))
    }
}

/// `S3FileHandle`: an open S3 object.
#[derive(Debug)]
struct S3File {
    url: String,
    requester: Requester,
    info: FileInfo,
    check: ReadCheck,
    /// what reads send and check of the object's version
    version: version::VersionRead,
    /// the whole object, once S3 sent it all, or another handle of the query downloaded it
    whole: crate::WholeFile,
    freshness: crate::Freshness,
}

fn copy(data: &[u8], buf: &mut [u8], offset: u64) -> usize {
    let start = usize::try_from(offset).unwrap_or(usize::MAX).min(data.len());
    let count = buf.len().min(data.len() - start);
    buf[..count].copy_from_slice(&data[start..start + count]);
    count
}

impl FileHandle for S3File {
    fn path(&self) -> &str {
        &self.url
    }

    /// `S3FileSystem::GetRangeRequest`.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        if offset >= self.info.size || buf.is_empty() {
            return Ok(0);
        }
        let len = buf
            .len()
            .min(usize::try_from(self.info.size - offset).unwrap_or(usize::MAX));
        if let Some(whole) = self.whole.get(&self.url)? {
            return Ok(copy(&whole, &mut buf[..len], offset));
        }
        let end = offset + len as u64 - 1;
        let mut headers = vec![("Range".to_string(), format!("bytes={offset}-{end}"))];
        headers.extend(self.check.headers());
        headers.extend(self.version.headers());
        let request_time = now_micros();
        let response = self
            .requester
            .send(&self.url, Operation::Get, &self.version.query(), &headers)?;
        let provider = self.requester.params().route.provider;
        if let Err(error) = self.version.check(&self.url, provider, &response) {
            self.check.forget(&self.url);
            return Err(error);
        }
        self.check.check(&self.url, &response)?;
        self.freshness.apply(&response, request_time);
        match response.status {
            // an S3 handle does not fall back to a whole download (`auto_fallback_to_full_file_download`): C++'s error
            200 | 206 | 202 if crate::ignored_range(&response, len) => {
                let whole = self
                    .whole
                    .fall_back(&self.url, response, self.info.size, &self.requester.http, || {
                        self.requester.download(&self.url, false, &self.version)
                    })?;
                Ok(copy(&whole, &mut buf[..len], offset))
            }
            200 | 206 | 202 => Ok(copy(&response.body, &mut buf[..len], 0)),
            _ => Err(status_error(
                &self.requester.params(),
                &response,
                Operation::Get,
                &self.url,
            )),
        }
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> Result<()> {
        Err(Error::new(
            ErrorKind::NotImplemented,
            "Writing to S3 files is not implemented yet",
        ))
    }

    fn size(&self) -> Result<u64> {
        Ok(self.info.size)
    }

    fn last_modified(&self) -> Result<Option<i64>> {
        Ok(self.info.last_modified)
    }

    /// `S3FileSystem::GetVersionTag`.
    fn version_tag(&self) -> Result<String> {
        Ok(version::version_tag(self.info.object_version.as_ref(), &self.info.etag))
    }

    fn cache_valid_until(&self) -> Option<i64> {
        self.freshness.get()
    }

    fn sync(&self) -> Result<()> {
        Ok(())
    }

    fn truncate(&self, _len: u64) -> Result<()> {
        Err(Error::new(
            ErrorKind::NotImplemented,
            "S3FileSystem: Truncate is not implemented!",
        ))
    }

    fn on_disk(&self) -> bool {
        false
    }
}

/// `S3FileHandle` opened for writing: an object uploaded as it is written ([`upload::Upload`]), complete once the
/// file is synced, and its multipart upload aborted if it is dropped before.
#[derive(Debug)]
struct S3WriteFile {
    url: String,
    requester: Requester,
    upload: upload::Upload,
}

impl FileHandle for S3WriteFile {
    fn path(&self) -> &str {
        &self.url
    }

    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> Result<usize> {
        Err(Error::new(
            ErrorKind::Internal,
            "Read called on file not opened in read mode",
        ))
    }

    /// `S3FileSystem::Write`.
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
        self.upload.write(&self.requester, buf, offset)
    }

    fn size(&self) -> Result<u64> {
        Ok(self.upload.written())
    }

    fn last_modified(&self) -> Result<Option<i64>> {
        Ok(None)
    }

    /// `S3FileSystem::FileSync`: the upload completed.
    fn sync(&self) -> Result<()> {
        self.upload.finish(&self.requester)
    }

    fn truncate(&self, _len: u64) -> Result<()> {
        Err(Error::new(
            ErrorKind::NotImplemented,
            "S3FileSystem: Truncate is not implemented!",
        ))
    }

    fn on_disk(&self) -> bool {
        false
    }
}

impl Drop for S3WriteFile {
    /// `AbortFileWrite`: an upload not completed leaves nothing.
    fn drop(&mut self) {
        self.upload.abandon(&self.requester);
    }
}

/// `S3UploadConfig::ReadFrom`: the upload sizes of the settings, within what the provider allows.
fn upload_config(opener: &dyn FileOpener, params: &AuthParams) -> Result<upload::Config> {
    let max_file_size = match opener
        .setting("s3_uploader_max_filesize")
        .filter(|value| !value.is_null())
    {
        None => upload::DEFAULT_MAX_FILESIZE,
        Some(value) => {
            // `DBConfig::ParseMemoryLimit`: a negative size or none is no limit
            let text = value.try_to_string()?;
            let lower = text.trim().to_lowercase();
            if lower.starts_with('-') || lower == "none" || lower == "null" {
                u64::MAX
            } else {
                match pintaildb_common::string_util::parse_formatted_bytes(&text) {
                    Ok(bytes) => bytes,
                    Err(message) if message == "Memory cannot be negative" => u64::MAX,
                    Err(message) => return Err(Error::new(ErrorKind::Parser, message)),
                }
            }
        }
    };
    let max_parts = match opener
        .setting("s3_uploader_max_parts_per_file")
        .filter(|value| !value.is_null())
    {
        None => upload::DEFAULT_MAX_PARTS_PER_FILE,
        Some(value) => value.try_to_string()?.parse().map_err(|_| {
            Error::new(
                ErrorKind::InvalidInput,
                "s3_uploader_max_parts_per_file must be a number",
            )
        })?,
    };
    upload::Config::new(
        max_file_size,
        max_parts,
        upload::Policy::for_provider(params.r2_profile),
    )
}

/// `S3FileSystem`.
#[derive(Debug, Default)]
pub struct S3FileSystem {
    /// `S3UrlScheme::GetAliasPrefixes` of the database's `s3_url_scheme_aliases` (`oss://`, ...), the schemes it
    /// serves besides its own
    alias_prefixes: parking_lot::RwLock<Vec<String>>,
}

/// What a listing says of an object, in the opener's metadata cache, so that opening it sends no HEAD. C++ hands it
/// to the handle the glob's caller opens (`ExtendedOpenFileInfo`, which skips the HEAD when it has the size, ETag and
/// last-modified time), and the handle puts it in the cache; here it goes in at once, for an object with all three.
/// `region` is the region S3 redirected the listing to (`AppendMatchingFiles`' `s3_region`), which opening the object
/// starts in.
fn remember_listed(
    cache: &pintaildb_common::file_system::MetadataCache,
    path: &str,
    object: &xml::ListedObject,
    region: Option<String>,
) {
    let (Ok(size), Some(last_modified)) = (object.size.parse::<u64>(), xml::parse_iso8601(&object.last_modified))
    else {
        return;
    };
    if object.etag.is_empty() {
        return;
    }
    cache.insert(
        path,
        pintaildb_common::file_system::CachedMetadata {
            size,
            last_modified: Some(last_modified),
            etag: object.etag.clone(),
            valid_until: None,
            object_version: None,
            region,
        },
    );
}

impl S3FileSystem {
    /// The S3 glob of `pattern`, or its files when there is nothing to list (in compatibility mode, or with no
    /// wildcard).
    fn lazy_glob(
        &self,
        pattern: &str,
        opener: &dyn FileOpener,
    ) -> Result<std::result::Result<glob::Glob, Vec<String>>> {
        let requester = Requester::new(pattern, opener)?;
        let params = requester.params();
        // in compatibility mode a glob character is part of the key
        if params.compatibility_mode {
            return Ok(Err(vec![pattern.to_string()]));
        }
        let parsed = ParsedUrl::parse(pattern, &params)?;
        // the wildcards are those before the URL parameters
        let display = url::display_url(pattern, &params);
        let Some(first_wildcard) = display.find(['*', '[', '\\']) else {
            return Ok(Err(vec![pattern.to_string()]));
        };
        if let Some(version) = &parsed.object_version {
            return Err(Error::new(
                ErrorKind::NotImplemented,
                format!(
                    "The {} parameter cannot be used with glob patterns",
                    version::parameter_name(version)
                ),
            ));
        }
        let display = display.to_string();
        let shared_path = &display[..first_wildcard];
        Ok(Ok(glob::Glob::new(
            requester,
            opener,
            &parsed,
            &display,
            shared_path,
            &parsed.key,
        )))
    }
}

/// The regions buckets were found in, by the host and the bucket they were asked of: what a client learns by looking at
/// an object, for the grants it signs after.
static REGIONS: Mutex<std::collections::BTreeMap<(String, String), String>> =
    Mutex::new(std::collections::BTreeMap::new());

impl S3FileSystem {
    /// [`FileSystem::read_grants`]: a presigned URL of each object, with the keys of its own secret.
    fn grants(
        paths: &[String],
        lifetime: std::time::Duration,
        look: bool,
        opener: &dyn FileOpener,
    ) -> Result<Option<Vec<ReadGrant>>> {
        // by what the parameters of a path come from: its secret, scheme and bucket
        let mut places: std::collections::HashMap<(Option<String>, &str), AuthParams> =
            std::collections::HashMap::new();
        let (date, datetime) = auth::now_stamps();
        let mut grants = Vec::with_capacity(paths.len());
        for path in paths {
            let secret = opener.secret(path, &auth::SECRET_TYPES)?.map(|secret| secret.name);
            let authority = path.find("://").map_or(0, |at| at + 3);
            let place = &path[..path[authority..].find('/').map_or(path.len(), |at| authority + at)];
            let mut seen = None;
            let params = match places.entry((secret, place)) {
                std::collections::hash_map::Entry::Occupied(known) => known.into_mut(),
                std::collections::hash_map::Entry::Vacant(new) => {
                    let requester = Requester::new(path, opener)?;
                    if !crate::grants::grantable(&requester.http) {
                        return Ok(None);
                    }
                    let parsed = ParsedUrl::parse(path, &requester.params())?;
                    let bucket = (parsed.host, parsed.bucket);
                    let region = REGIONS.lock().get(&bucket).cloned();
                    if let Some(region) = region {
                        requester.set_region(&region)?;
                    }
                    if look {
                        seen = requester.file_info(path, false)?.map(|info| info.seen());
                        if let Some(region) = requester.redirected_region() {
                            let mut regions = REGIONS.lock();
                            if regions.len() >= 10_000 {
                                regions.clear();
                            }
                            regions.insert(bucket, region);
                        }
                    }
                    new.insert(requester.params())
                }
            };
            // parameters in the URL can be credentials of its own
            if params.url_parameters && path.contains('?') {
                return Ok(None);
            }
            let parsed = ParsedUrl::parse(path, params)?;
            let url = |method: Method| {
                let (host, path) = (&parsed.host, &parsed.encoded_path);
                let stamps = (date.as_str(), datetime.as_str());
                auth::presigned_query(params, method.name(), host, path, lifetime.as_secs(), stamps)
                    .map(|query| parsed.object_url(&query))
            };
            let (Some(get), Some(head)) = (url(Method::Get), url(Method::Head)) else {
                return Ok(None);
            };
            grants.push(ReadGrant {
                path: path.clone(),
                get,
                head,
                seen,
            });
        }
        Ok(Some(grants))
    }
}

impl FileSystem for S3FileSystem {
    fn name(&self) -> &str {
        "S3FileSystem"
    }

    /// `S3FileSystem::CanHandleFile`: the built-in schemes, and the aliases.
    fn can_handle(&self, path: &str) -> bool {
        // every path the file systems are asked about comes here: local ones and built-in schemes take no lock
        if auth::match_scheme(path).is_some() {
            return true;
        }
        if !path.contains("://") {
            return false;
        }
        auth::match_scheme_with_aliases(path, &self.alias_prefixes.read()).is_some()
    }

    fn apply_settings(&self, opener: &dyn FileOpener) {
        let prefixes = auth::alias_prefixes(opener.setting("s3_url_scheme_aliases").as_ref());
        if *self.alias_prefixes.read() != prefixes {
            *self.alias_prefixes.write() = prefixes;
        }
    }

    fn open(&self, path: &str, flags: OpenFlags, opener: &dyn FileOpener) -> Result<Box<dyn FileHandle>> {
        let writing = flags.write || flags.create || flags.create_new;
        if flags.read && writing {
            return Err(Error::new(
                ErrorKind::NotImplemented,
                "Cannot open an HTTP file for both reading and writing",
            ));
        }
        if flags.append {
            return Err(Error::new(
                ErrorKind::NotImplemented,
                "Cannot open an HTTP file for appending",
            ));
        }
        let requester = Requester::new(path, opener)?;
        if writing {
            // what was known of the object is not what it will be (`Initialize` of a handle open for writing)
            if let Some(cache) = opener.metadata_cache() {
                cache.erase(path);
            }
            let config = upload_config(opener, &requester.params())?;
            // the URL must name an object, and no version of it: S3 makes those
            if let Some(version) = ParsedUrl::parse(path, &requester.params())?.object_version {
                return Err(Error::new(
                    ErrorKind::NotImplemented,
                    format!("{} is only supported for reading", version::parameter_name(&version)),
                ));
            }
            return Ok(Box::new(S3WriteFile {
                url: path.to_string(),
                requester,
                upload: upload::Upload::new(path, config),
            }));
        }
        requester.start_in_cached_region(path, opener)?;
        let etag_checks = !opener_flag(opener, "unsafe_disable_etag_checks");
        // `requested_version`: what the URL chose
        let requested = ParsedUrl::parse(path, &requester.params())?.object_version;
        let version_read = |version: Option<&pintaildb_common::file_system::ObjectVersion>| {
            version::VersionRead::new(
                requested.as_ref(),
                version,
                requester.pinning,
                etag_checks,
                &requester.params(),
            )
        };
        // the version the open saw (or the metadata cache had), for a download after it
        let seen = std::cell::RefCell::new(None);
        let (mut info, check) = open_file_info(
            path,
            opener,
            || {
                let info = file_info_through_cache(path, opener, || requester.file_info(path, false))?;
                *seen.borrow_mut() = info.as_ref().and_then(|info| info.object_version.clone());
                Ok(info)
            },
            || requester.download(path, false, &version_read(seen.borrow().as_ref())),
            // a download must be of the generation the open saw, or the URL chose
            |whole| {
                crate::CachedCheck::default()
                    .with_generation(version_read(seen.borrow().as_ref()).cached_generation())
                    .check(path, &whole.cache_entry())
                    .inspect_err(|_| crate::forget_global(path, opener))
            },
        )?
        .expect("a missing object is an error here");
        let whole = info.body.take();
        let version = version_read(info.object_version.as_ref());
        let check = if version.replaces_etag_check() {
            check.without_etag()
        } else if version.pins() {
            check.without_condition()
        } else {
            check
        };
        let expect = crate::CachedCheck::new(&check).with_generation(version.cached_generation());
        let freshness = crate::Freshness::new(&info, &requester.http);
        Ok(Box::new(S3File {
            url: path.to_string(),
            requester,
            check,
            version,
            info,
            whole: crate::WholeFile::new(whole, opener, false, expect),
            freshness,
        }))
    }

    fn read_grants(
        &self,
        paths: &[String],
        lifetime: std::time::Duration,
        look: bool,
        opener: &dyn FileOpener,
    ) -> Result<Option<Vec<ReadGrant>>> {
        Self::grants(paths, lifetime, look, opener)
    }

    /// `S3GlobResult`: the objects whose keys match `pattern`, in key order.
    fn glob(&self, pattern: &str, opener: &dyn FileOpener) -> Result<Vec<String>> {
        match self.lazy_glob(pattern, opener)? {
            Ok(glob) => glob.expand(),
            Err(files) => Ok(files),
        }
    }

    /// `S3FileSystem::GlobFilesExtended`: the listing a page at a time.
    fn glob_files(&self, pattern: &str, opener: &dyn FileOpener) -> Result<Box<dyn GlobFiles>> {
        Ok(match self.lazy_glob(pattern, opener)? {
            Ok(glob) => Box::new(glob),
            Err(files) => Box::new(FoundFiles(Some(files))),
        })
    }

    /// `HTTPFileSystem::FileExists`: whether S3 has the object.
    fn file_exists(&self, path: &str, opener: &dyn FileOpener) -> Result<bool> {
        Ok(self.stats(path, opener)?.is_some())
    }

    /// `S3FileSystem::DirectoryExists`: object storage has every directory.
    fn directory_exists(&self, _path: &str, _opener: &dyn FileOpener) -> Result<bool> {
        Ok(true)
    }

    fn stats(&self, path: &str, opener: &dyn FileOpener) -> Result<Option<FileStats>> {
        let requester = Requester::new(path, opener)?;
        requester.start_in_cached_region(path, opener)?;
        let info = open_file_info(
            path,
            opener,
            || file_info_through_cache(path, opener, || requester.file_info(path, true)),
            || requester.download(path, true, &version::VersionRead::default()),
            |_| Ok(()),
        )?;
        Ok(info.map(|(info, _)| FileStats {
            size: info.size,
            last_modified: info.last_modified,
            is_directory: false,
        }))
    }

    /// `S3FileSystem::RemoveFile`: a DELETE of the object.
    fn remove_file(&self, path: &str, opener: &dyn FileOpener) -> Result<()> {
        let requester = Requester::new(path, opener)?;
        let response = requester
            .try_send(path, Operation::Delete, &[], &[], Bytes::new())?
            .map_err(|error| {
                Error::new(
                    ErrorKind::Io,
                    format!("S3 delete request for \"{path}\" could not be completed: {}", error.0),
                )
            })?;
        if response.status != 200 && response.status != 204 {
            return Err(status_error(&requester.params(), &response, Operation::Delete, path));
        }
        Ok(())
    }

    /// `S3FileSystem::RemoveFiles`: the files in bulk deletes (`POST ?delete`), one a bucket and its credentials, of
    /// at most the provider's keys a request (1000, R2's 700).
    fn remove_files(&self, paths: &[String], opener: &dyn FileOpener) -> Result<()> {
        // by bucket and the parameters its requests are signed with: the keys and the path of each
        /// A bucket's bulk deletes: its URL, the parameters they are signed with, and the key and path of each file.
        type Batch<'a> = (String, AuthParams, Vec<(String, &'a str)>);
        let mut batches: Vec<Batch<'_>> = Vec::new();
        for path in paths {
            let params = AuthParams::resolve(path, opener)?;
            let parsed = ParsedUrl::parse(path, &params)?;
            let bucket = parsed.bucket_url("");
            let entry = (parsed.key, path.as_str());
            match batches
                .iter_mut()
                .find(|(found_bucket, found_params, _)| *found_bucket == bucket && *found_params == params)
            {
                Some((_, _, entries)) => entries.push(entry),
                None => batches.push((bucket, params, vec![entry])),
            }
        }
        for (_, params, entries) in batches {
            let maximum = if params.r2_profile { 700 } else { 1000 };
            let requester = Requester::new(entries[0].1, opener)?;
            for chunk in entries.chunks(maximum) {
                let keys: Vec<String> = chunk.iter().map(|(key, _)| key.clone()).collect();
                let body = Bytes::from(xml::delete_objects(&keys));
                let url = chunk[0].1;
                // C++'s display URL: the path the request's secret was looked up by, the first of the batch
                let display = || url.to_string();
                let response = requester
                    .try_send(url, Operation::DeleteObjects, &[("delete", "")], &[], body)?
                    .map_err(|error| {
                        Error::new(
                            ErrorKind::Io,
                            format!(
                                "S3 bulk delete request for \"{}\" could not be completed: {}",
                                display(),
                                error.0
                            ),
                        )
                    })?;
                if response.status != 200 {
                    return Err(status_error(
                        &requester.params(),
                        &response,
                        Operation::DeleteObjects,
                        &display(),
                    ));
                }
                let errors = xml::parse_delete_objects(&String::from_utf8_lossy(&response.body)).ok_or_else(|| {
                    Error::new(
                        ErrorKind::Io,
                        format!("Malformed S3 bulk delete response for \"{}\"", display()),
                    )
                })?;
                if !errors.is_empty() {
                    let described: Vec<String> = errors
                        .iter()
                        .map(|error| {
                            let mut text = format!("\"{}\": {}", error.key, error.code);
                            if !error.message.is_empty() {
                                text += &format!(": {}", error.message);
                            }
                            text
                        })
                        .collect();
                    return Err(Error::new(
                        ErrorKind::Io,
                        format!("S3 bulk delete for \"{}\" failed: {}", display(), described.join("; ")),
                    ));
                }
            }
        }
        Ok(())
    }

    fn create_directory(&self, _path: &str, _opener: &dyn FileOpener) -> Result<()> {
        // `S3FileSystem::CreateDirectory`: nothing to make
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::TestServer;
    use pintaildb_common::file_system::{DownloadCache, SecretValues};
    use pintaildb_common::value::Value;
    use std::sync::Arc;

    /// An opener of a GCS secret for the test server, with the settings given and the downloads of one query.
    struct GcsQuery(u16, Vec<(&'static str, &'static str)>, Arc<DownloadCache>);

    impl FileOpener for GcsQuery {
        fn setting(&self, name: &str) -> Option<Value> {
            self.1
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| Value::varchar(*value))
        }
        fn secret(&self, _path: &str, _types: &[&str]) -> Result<Option<SecretValues>> {
            let text = |key: &str, value: String| (key.to_string(), Value::varchar(value));
            Ok(Some(SecretValues {
                name: "g".into(),
                secret_type: "gcs".into(),
                provider: "config".into(),
                values: vec![
                    text("key_id", "key".into()),
                    text("secret", "secret".into()),
                    text("endpoint", format!("127.0.0.1:{}", self.0)),
                    text("url_style", "path".into()),
                    ("use_ssl".to_string(), Value::boolean(false)),
                ],
            }))
        }
        fn download_cache(&self) -> Option<Arc<DownloadCache>> {
            Some(self.2.clone())
        }
    }

    /// The rest of a stuck read is asked for with the same signature, in a header or in the URL.
    #[test]
    fn a_stuck_read_goes_on_with_its_signature() {
        struct Settings(u16);
        impl FileOpener for Settings {
            fn setting(&self, name: &str) -> Option<Value> {
                Some(Value::varchar(match name {
                    "s3_endpoint" => format!("127.0.0.1:{}", self.0),
                    "s3_url_style" => "path".into(),
                    "s3_use_ssl" => "false".into(),
                    "s3_region" => "eu-west-1".into(),
                    "s3_access_key_id" => "key".into(),
                    "s3_secret_access_key" => "secret".into(),
                    _ => return None,
                }))
            }
        }
        let server = TestServer::start();
        let data: Vec<u8> = (0..20_000u32).map(|i| (i * 7 + i / 251) as u8).collect();
        server.put("bucket/f", data.clone());
        *server.behaviour.credentials.lock().unwrap() = Some(crate::test_server::S3Credentials {
            key_id: "key".into(),
            secret: "secret".into(),
            region: "eu-west-1".into(),
        });
        let path = "s3://bucket/f".to_string();
        let minutes = std::time::Duration::from_secs(300);
        let grants = S3FileSystem::grants(std::slice::from_ref(&path), minutes, false, &Settings(server.port));
        let params = HttpParams {
            stalled_after_ms: 300,
            ..HttpParams::default()
        };
        let mut requester = Requester::new(&path, &Settings(server.port)).unwrap();
        requester.http.stalled_after_ms = 300;
        let range = [("Range".to_string(), "bytes=100-9999".to_string())];
        let hang = || *server.behaviour.hang_next.lock().unwrap() = Some((Some(1000), 1));
        hang();
        let in_url = client::request(Method::Get, &grants.unwrap().unwrap()[0].get, &range, &params).unwrap();
        hang();
        let in_header = requester.send(&path, Operation::Get, &[], &range).unwrap();
        for response in [in_url, in_header] {
            assert_eq!((response.status, &response.body[..]), (206, &data[100..10_000]));
        }
        let requests = server.behaviour.requests.lock().unwrap();
        let ranges: Vec<_> = requests
            .iter()
            .flat_map(|(_, headers)| headers.iter().filter(|(name, _)| name == "range"))
            .map(|(_, value)| value.as_str())
            .collect();
        assert_eq!(ranges, ["bytes=100-9999", "bytes=1100-9999"].repeat(2));
    }

    #[test]
    fn a_throttled_head_is_the_answer() {
        use std::sync::atomic::Ordering;
        struct Settings(u16);
        impl FileOpener for Settings {
            fn setting(&self, name: &str) -> Option<Value> {
                Some(Value::varchar(match name {
                    "s3_endpoint" => format!("127.0.0.1:{}", self.0),
                    "s3_url_style" => "path".into(),
                    "s3_use_ssl" => "false".into(),
                    "http_retry_wait_ms" | "http_retry_backoff" | "http_retries" => "1".into(),
                    _ => return None,
                }))
            }
        }
        let server = TestServer::start();
        server.put("bucket/f.csv", b"i\n1\n".to_vec());
        let b = &server.behaviour;
        let fs = S3FileSystem {
            alias_prefixes: Default::default(),
        };
        let open = |status: &'static str, left: usize| {
            *b.refuse_heads.lock().unwrap() = Some((status, "Retry-After: 0\r\n", left));
            b.heads.store(0, Ordering::SeqCst);
            b.gets.store(0, Ordering::SeqCst);
            let opened = fs.open("s3://bucket/f.csv", OpenFlags::READ, &Settings(server.port));
            let opened = opened.map(|file| file.size().unwrap()).map_err(|e| e.to_string());
            (opened, b.heads.load(Ordering::SeqCst), b.gets.load(Ordering::SeqCst))
        };
        // the first try, one retry and five more
        let (opened, heads, gets) = open("503 Slow Down", usize::MAX);
        let error = opened.unwrap_err();
        assert!(
            error.contains("(HTTP 503 ") && error.contains("asked for fewer requests: "),
            "{error}"
        );
        assert_eq!((heads, gets), (7, 0));
        assert_eq!(open("503 Slow Down", 3), (Ok(4), 4, 0));
        assert_eq!(open("405 Method Not Allowed", usize::MAX), (Ok(4), 1, 1));
    }

    #[test]
    fn a_download_of_another_generation_is_not_read_by_a_handle_that_opened_this_one() {
        let server = TestServer::start();
        server.put("bucket/g.csv", b"i\n1\n2\n".to_vec());
        let downloads = Arc::new(DownloadCache::new());
        let query = |settings| GcsQuery(server.port, settings, downloads.clone());
        let fs = S3FileSystem {
            alias_prefixes: Default::default(),
        };
        let url = "gs://bucket/g.csv";
        // opened at generation 1: its reads must be of it, whatever the ETag
        let opened = fs.open(url, OpenFlags::READ, &query(vec![])).unwrap();
        // overwritten with the same size and ETag; another handle of the query downloads generation 2
        server.put("bucket/g.csv", b"i\n5\n6\n".to_vec());
        let downloaded = fs
            .open(url, OpenFlags::READ, &query(vec![("force_download", "true")]))
            .unwrap();
        let mut buf = vec![0u8; 6];
        assert_eq!(downloaded.read_at(&mut buf, 0).unwrap(), 6);
        assert_eq!(buf, b"i\n5\n6\n");
        assert_eq!(
            opened.read_at(&mut buf, 0).unwrap_err().to_string(),
            format!(
                "HTTP Error: Cached contents of file \"{url}\" do not match the version captured when it was opened"
            )
        );
        // with the check off, the generation is not checked either
        let unchecked = GcsQuery(
            server.port,
            vec![("unsafe_disable_etag_checks", "true")],
            Arc::new(DownloadCache::new()),
        );
        let old = fs.open(url, OpenFlags::READ, &unchecked).unwrap();
        server.put("bucket/g.csv", b"i\n7\n8\n".to_vec());
        let other = GcsQuery(server.port, vec![("force_download", "true")], unchecked.2.clone());
        fs.open(url, OpenFlags::READ, &other).unwrap();
        assert_eq!(old.read_at(&mut buf, 0).unwrap(), 6);
        assert_eq!(buf, b"i\n7\n8\n");
    }

    #[test]
    fn keys_match_by_segment() {
        let m = |key: &str, pattern: &str| {
            glob::segments_match(&glob::split(key), &glob::split(pattern), glob::MatchMode::Complete)
        };
        assert!(m("a/b.csv", "a/*.csv"));
        assert!(!m("a/b/c.csv", "a/*.csv"));
        assert!(m("a/b/c.csv", "a/**/*.csv"));
        assert!(m("a/c.csv", "a/**/*.csv"));
        assert!(m("a/b/c/d", "a/**"));
        assert!(!m("b/c.csv", "a/**"));
        assert!(m("x1.parquet", "x[0-9].parquet"));
    }
}
