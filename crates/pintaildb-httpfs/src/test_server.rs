//! A small HTTP/1.1 server for tests (feature `test-server`): it serves files from memory on 127.0.0.1, with HEAD,
//! GET and `Range: bytes=a-b`, keeps connections open, and can act as the servers the file system must cope with:
//! one that refuses HEAD, one that ignores ranges, one that fails for a while. It counts what it was asked.
//!
//! It is also a small S3, path-style (`/bucket/key`): a GET of `/bucket/?list-type=2&prefix=...` lists the keys
//! (`ListObjectsV2`, a page at a time if asked), and with [`S3Credentials`] set every request must carry a valid
//! AWS Signature Version 4, which it checks by rebuilding the signature from the request it got. It answers a request
//! signed for another region than the bucket's with S3's 400 that names the bucket's.
//!
//! It takes writes as S3 does: a PUT of an object, a DELETE, and multipart uploads (`POST ?uploads`, a PUT of each
//! part, `POST ?uploadId` to complete, `DELETE ?uploadId` to abort), with S3's 5 MiB minimum for every part but the
//! last, and bulk deletes (`POST /bucket/?delete`, whose `Content-MD5` must be its body's). A signed request's
//! `x-amz-content-sha256` must be its body's.
//!
//! [`TestProxy`] is an HTTP proxy in front of it, as curl uses one: plain requests in absolute form, HTTPS through
//! `CONNECT`, Basic authentication if asked for.
//!
//! [`TestServer::start_tls`] serves the same over TLS, with a certificate for `127.0.0.1` and `localhost` issued by
//! [`TEST_CA_PEM`], which no client trusts unless told to.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// The CA that issued the certificate of [`TestServer::start_tls`]: trust it with `ca_cert_file` (a test key, of no
/// use outside tests).
pub const TEST_CA_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIBfzCCASSgAwIBAgIUK8D7hP7CEtVgZZRCV3zWYebVm/AwCgYIKoZIzj0EAwIw
HDEaMBgGA1UEAwwRUGludGFpbERCIHRlc3QgQ0EwIBcNMjYxMjA4MDkzMTA3WhgP
MjEyNjExMTQwOTMxMDdaMBwxGjAYBgNVBAMMEVBpbnRhaWxEQiB0ZXN0IENBMFkw
EwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEP/+RI6b5tErvbqtnZIyVvAq+cVMyNc8K
qH9CE93HK1LfIk9zEFxSxSAMOiJ/yVuB6TZTBuTdHrvSk3AIiq/77KNCMEAwHQYD
VR0OBBYEFCz0m/p/WvWl8igIDhRQ1emR/G6ZMA8GA1UdEwEB/wQFMAMBAf8wDgYD
VR0PAQH/BAQDAgEGMAoGCCqGSM49BAMCA0kAMEYCIQC7VD/pWq0oRgBiEFYTk1CB
6uQ1lZhk5cNLxb2Fa4qQJwIhAOQxX3uD8T0wXSWmuhfT+OJeuHQU+t4IHrpr6igA
kLs6
-----END CERTIFICATE-----
";

/// The certificate of [`TestServer::start_tls`], for `127.0.0.1` and `localhost`.
const TEST_SERVER_CERT_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIBhTCCASugAwIBAgIUTsZgeVuC36CbPCp/3TPXrVmSBW0wCgYIKoZIzj0EAwIw
HDEaMBgGA1UEAwwRUGludGFpbERCIHRlc3QgQ0EwIBcNMjYxMjA4MDkzMTA3WhgP
MjEyNjExMTQwOTMxMDdaMBQxEjAQBgNVBAMMCWxvY2FsaG9zdDBZMBMGByqGSM49
AgEGCCqGSM49AwEHA0IABLaqTc3dIwCkkYkjMBpc2vpTOCFF1/hWOaHxcKgr+A+u
CblUtcbxUXPaj44t1vx3dPoRcPUTkr790rXqv37+amujUTBPMBoGA1UdEQQTMBGC
CWxvY2FsaG9zdIcEfwAAATAMBgNVHRMBAf8EAjAAMA4GA1UdDwEB/wQEAwIHgDAT
BgNVHSUEDDAKBggrBgEFBQcDATAKBggqhkjOPQQDAgNIADBFAiArzPzj/Wrhip+u
tzwJqKC2DNUI3ZzzOkjPiHwX0mph/QIhAM8kwR+MGwgX54mi9WXVoG5ic26kDflB
IklkDlZ3RggI
-----END CERTIFICATE-----
";

/// Its key (PKCS #8).
const TEST_SERVER_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgx6RVGRLIOtungHwl
zsKmB2yr0mC1Db2Zs74+MUVXq1uhRANCAAS2qk3N3SMApJGJIzAaXNr6UzghRdf4
Vjmh8XCoK/gPrgm5VLXG8VFz2o+OLdb8d3T6EXD1E5K+/dK16r9+/mpr
-----END PRIVATE KEY-----
";

/// The keys a request must be signed with, and the bucket's region.
#[derive(Debug, Clone, Default)]
pub struct S3Credentials {
    pub key_id: String,
    pub secret: String,
    pub region: String,
}

/// A multipart upload begun: the object's path, and its parts by number.
pub type Upload = (String, BTreeMap<u64, Vec<u8>>);

/// What the server does, and what it was asked.
#[derive(Debug, Default)]
pub struct Behaviour {
    /// requests must be signed with these
    pub credentials: Mutex<Option<S3Credentials>>,
    /// a request signed with another key gets 400 with this S3 error code (`ExpiredToken`, ...), not 403
    pub stale_key_code: Mutex<Option<String>>,
    /// the requests signed for a region other than the bucket's (answered with a 400 naming it)
    pub wrong_region_answers: AtomicUsize,
    /// a listing has at most this many keys a page; 0 for all
    pub list_page_size: AtomicUsize,
    /// listings take no notice of `start-after`
    pub ignore_start_after: AtomicBool,
    /// the listings asked for
    pub lists: AtomicUsize,
    /// the next this many listings of this prefix get 503 `SlowDown`
    pub throttle_prefix: Mutex<Option<(String, usize)>>,
    /// each listing waits this long before it answers
    pub list_delay_ms: AtomicUsize,
    /// the listings being answered, and the most there were at once
    pub lists_in_flight: AtomicUsize,
    pub most_lists_in_flight: AtomicUsize,
    /// every request for one of these paths (`/name`) gets this status, or no answer where that is empty
    pub refuse_paths: Mutex<HashMap<String, &'static str>>,
    /// a request for one of these paths (`/name`), or with one of these methods for one (`PUT /name`), gets a 307 to the
    /// URL
    pub redirects: Mutex<HashMap<String, String>>,
    /// a file is only given where what follows its name is this (`token=...`), otherwise 401
    pub token: Mutex<Option<&'static str>>,
    /// HEAD is answered with 405
    pub refuse_head: AtomicBool,
    /// how HEADs are answered in place of what they ask for: the status, more headers, and how many of them
    pub refuse_heads: Mutex<Option<(&'static str, &'static str, usize)>>,
    /// a GET with a range gets the whole file, as 200
    pub ignore_ranges: AtomicBool,
    /// a GET with a range gets a 206 with the first half of what it asked for, with no ETag and its conditions
    /// (`If-Match`) not checked, as a proxy that mangles ranges sends it; a GET without a range is answered as ever
    pub short_ranges: AtomicBool,
    /// each GET of a file waits this long before it is answered
    pub get_delay_ms: AtomicUsize,
    /// the GETs of files being answered, and the most there were at once
    pub gets_in_flight: AtomicUsize,
    pub most_gets_in_flight: AtomicUsize,
    /// the next `.1` answers stop after `.0` bytes of their body, or before their status where that is none, and
    /// nothing more comes until the client gives up; an answer to HEAD has no body to stop in
    pub hang_next: Mutex<Option<(Option<usize>, usize)>>,
    /// the answers that have stopped so, and whose client has not given up
    pub hanging: AtomicUsize,
    /// the answers to GETs of files have no `Content-Length`, and come in chunks
    pub chunked: AtomicBool,
    /// bodies are sent in pieces of `.0` bytes, one each `.1` ms
    pub trickle: Mutex<Option<(usize, u64)>>,
    /// the requests with a signature in the URL (presigned) that were let through
    pub presigned: AtomicUsize,
    /// the next this many requests get 503
    pub fail_next: AtomicUsize,
    /// GETs of a range that starts within these bytes of a file get 503 `SlowDown`, the next `.2` of them, with this
    /// `Retry-After`
    pub throttle_range: Mutex<Option<(std::ops::Range<usize>, &'static str, usize)>>,
    /// the GETs answered so
    pub throttled: AtomicUsize,
    /// requests by method
    pub heads: AtomicUsize,
    pub gets: AtomicUsize,
    /// the bytes sent in bodies
    pub body_bytes: AtomicUsize,
    /// the multipart uploads begun and neither completed nor aborted: by upload ID, the object's path and the parts
    pub uploads: Mutex<HashMap<String, Upload>>,
    /// the multipart uploads completed, and aborted
    pub completed_uploads: AtomicUsize,
    pub aborted_uploads: AtomicUsize,
    /// the PUTs of whole objects
    pub object_puts: AtomicUsize,
    /// a part with this number gets 403 (0 for none)
    pub refuse_part: AtomicUsize,
    /// each PUT of a part waits this long before it is taken
    pub part_delay_ms: AtomicUsize,
    /// the PUTs of parts being taken now, and the most there were at once
    pub parts_in_flight: AtomicUsize,
    pub most_parts_in_flight: AtomicUsize,
    /// the DELETEs of objects, and the bulk deletes (`POST ?delete`) with the keys each named
    pub deletes: AtomicUsize,
    pub bulk_deletes: Mutex<Vec<usize>>,
    /// a bulk delete answers this key (`/bucket/key`) with an `<Error>`, and leaves it
    pub refuse_delete: Mutex<Option<String>>,
    /// a `Cache-Control` header for the answers to HEAD and GET of files
    pub cache_control: Mutex<Option<String>>,
    /// the answers to HEAD and GET of files have neither an ETag nor a `Last-Modified`
    pub no_validators: AtomicBool,
    /// the ETags of files by path (`/name`), `"v1"` where none is set
    pub etags: Mutex<HashMap<String, String>>,
    /// `If-Match` is not checked (the answer has the file's ETag, whatever was asked)
    pub ignore_if_match: AtomicBool,
    /// the next this many requests get S3's 400 `RequestTimeout`
    pub time_out_next: AtomicUsize,
    /// the next this many completions of multipart uploads get a 200 with an `InternalError` document, and complete
    /// nothing
    pub fail_completions: AtomicUsize,
    /// each request's method and headers (names in lower case), in the order they came
    pub requests: Mutex<Vec<Request>>,
    /// each request's path and query, in the same order
    pub targets: Mutex<Vec<String>>,
    /// every content each file has had, oldest first: version `vN` (`x-amz-version-id`), generation `N`
    /// (`x-goog-generation`), and `versionId=vN` reads it
    pub versions: Mutex<HashMap<String, Vec<Vec<u8>>>>,
}

/// A request's method and its headers.
pub type Request = (String, Vec<(String, String)>);

/// A running server; it stops with the process.
#[derive(Debug, Clone)]
pub struct TestServer {
    pub port: u16,
    /// served over TLS ([`TestServer::start_tls`])
    pub tls: bool,
    pub files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    pub behaviour: Arc<Behaviour>,
}

impl TestServer {
    pub fn start() -> Self {
        Self::start_with("127.0.0.1", None)
    }

    /// A server at `address` of this machine.
    pub fn start_at(address: &str) -> Self {
        Self::start_with(address, None)
    }

    /// A server that speaks TLS, with a certificate [`TEST_CA_PEM`] issued.
    pub fn start_tls() -> Self {
        use rustls_pki_types::pem::PemObject;
        use rustls_pki_types::{CertificateDer, PrivateKeyDer};
        use tokio_rustls::rustls;
        let certificates = CertificateDer::pem_slice_iter(TEST_SERVER_CERT_PEM.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .expect("the test certificate");
        let key = PrivateKeyDer::from_pem_slice(TEST_SERVER_KEY_PEM.as_bytes()).expect("the test key");
        #[allow(
            deprecated,
            reason = "ring is the provider the build has; rustls advises against it for lack of post-quantum keys"
        )]
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_no_client_auth()
            .with_single_cert(certificates, key)
            .expect("the test certificate and key");
        Self::start_with("127.0.0.1", Some(Arc::new(config)))
    }

    fn start_with(address: &str, tls: Option<Arc<tokio_rustls::rustls::ServerConfig>>) -> Self {
        let listener = TcpListener::bind((address, 0)).expect("a port");
        let port = listener.local_addr().unwrap().port();
        let server = Self {
            port,
            tls: tls.is_some(),
            files: Arc::default(),
            behaviour: Arc::default(),
        };
        let shared = server.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let shared = shared.clone();
                let tls = tls.clone();
                std::thread::spawn(move || match tls {
                    // a client that refuses the certificate ends the handshake, and the connection
                    Some(config) => {
                        if let Ok(connection) = tokio_rustls::rustls::ServerConnection::new(config) {
                            shared.serve(tokio_rustls::rustls::StreamOwned::new(connection, stream));
                        }
                    }
                    None => shared.serve(stream),
                });
            }
        });
        server
    }

    /// The URL of `name` (`/name`).
    pub fn url(&self, name: &str) -> String {
        let scheme = if self.tls { "https" } else { "http" };
        format!("{scheme}://127.0.0.1:{}/{name}", self.port)
    }

    pub fn put(&self, name: &str, data: Vec<u8>) {
        self.store(format!("/{name}"), data);
    }

    /// The ETag of the file at `path`.
    fn etag(&self, path: &str) -> String {
        let etags = self.behaviour.etags.lock().unwrap();
        etags.get(path).cloned().unwrap_or_else(|| "\"v1\"".to_string())
    }

    /// The file at `path` now has `data`, a new version of it; the number of that version.
    fn store(&self, path: String, data: Vec<u8>) -> usize {
        let mut versions = self.behaviour.versions.lock().unwrap();
        let history = versions.entry(path.clone()).or_default();
        history.push(data.clone());
        self.files.lock().unwrap().insert(path, data);
        history.len()
    }

    pub(crate) fn serve(&self, stream: impl std::io::Read + Write) {
        let mut reader = BufReader::new(stream);
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let mut parts = line.split_whitespace();
            let (Some(method), Some(path)) = (parts.next().map(str::to_string), parts.next().map(str::to_string))
            else {
                return;
            };
            // a request through a proxy names its target whole (absolute form)
            let path = match path.split_once("://") {
                Some((_, rest)) => rest
                    .find('/')
                    .map_or_else(|| "/".to_string(), |start| rest[start..].to_string()),
                None => path,
            };
            let mut range = None;
            let mut headers = Vec::new();
            let mut content_length = 0usize;
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap_or(0) == 0 {
                    return;
                }
                let header = header.trim_end();
                if header.is_empty() {
                    break;
                }
                if let Some((name, value)) = header.split_once(':') {
                    if name.eq_ignore_ascii_case("range") {
                        range = value.trim().strip_prefix("bytes=").and_then(|r| {
                            let (a, b) = r.split_once('-')?;
                            Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?))
                        });
                    }
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.trim().parse().unwrap_or(0);
                    }
                    headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
                }
            }
            let mut body = vec![0; content_length];
            if std::io::Read::read_exact(&mut reader, &mut body).is_err() {
                return;
            }
            self.behaviour
                .requests
                .lock()
                .unwrap()
                .push((method.clone(), headers.clone()));
            self.behaviour.targets.lock().unwrap().push(path.clone());
            let head = method == "HEAD";
            if head {
                self.behaviour.heads.fetch_add(1, Ordering::SeqCst);
            } else {
                self.behaviour.gets.fetch_add(1, Ordering::SeqCst);
            }
            let taken = |count: &AtomicUsize| {
                count
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok()
            };
            let completion = method == "POST" && path.contains("uploadId=");
            let redirect = {
                let redirects = self.behaviour.redirects.lock().unwrap();
                let name = path.split('?').next().unwrap_or_default();
                let location = redirects
                    .get(name)
                    .or_else(|| redirects.get(&format!("{method} {name}")));
                location.map(|location| {
                    format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n")
                })
            };
            let response = match self.check_signature(&method, &path, &headers, &body) {
                Some(refusal) => refusal,
                None if redirect.is_some() => redirect.unwrap_or_default().into_bytes(),
                None if taken(&self.behaviour.time_out_next) => {
                    Self::s3_error("400 Bad Request", "RequestTimeout", "", "")
                }
                None if completion && taken(&self.behaviour.fail_completions) => {
                    Self::s3_error("200 OK", "InternalError", "", "")
                }
                None => match (method.as_str(), path.split_once('?')) {
                    ("GET", Some((bucket, query))) if query.split('&').any(|p| p == "list-type=2") => {
                        self.list(bucket, query)
                    }
                    ("PUT" | "POST" | "DELETE", _) => self.write(&method, &path, &headers, body),
                    _ => {
                        let header = |wanted: &str| {
                            headers
                                .iter()
                                .find(|(name, _)| name == wanted)
                                .map(|(_, value)| value.as_str())
                        };
                        // a file's query string (a presigned URL's, say) is not part of its name; `versionId` picks
                        // a version of it
                        let (file, query) = path.split_once('?').unwrap_or((path.as_str(), ""));
                        let version_id = query.split('&').find_map(|p| p.strip_prefix("versionId="));
                        let conditions = Conditions {
                            if_match: header("if-match"),
                            generation_match: header("x-goog-if-generation-match"),
                            version_id,
                        };
                        if !head {
                            let at_once = self.behaviour.gets_in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                            self.behaviour.most_gets_in_flight.fetch_max(at_once, Ordering::SeqCst);
                            let delay = self.behaviour.get_delay_ms.load(Ordering::SeqCst);
                            std::thread::sleep(std::time::Duration::from_millis(delay as u64));
                        }
                        let answer = if self.behaviour.token.lock().unwrap().is_some_and(|token| token != query) {
                            b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".to_vec()
                        } else {
                            self.answer(head, &percent_decode(file), range, &conditions)
                        };
                        if !head {
                            self.behaviour.gets_in_flight.fetch_sub(1, Ordering::SeqCst);
                        }
                        answer
                    }
                },
            };
            let body_at = response
                .windows(4)
                .position(|bytes| bytes == b"\r\n\r\n")
                .map_or(response.len(), |at| at + 4);
            let hangs = match &mut *self.behaviour.hang_next.lock().unwrap() {
                Some((after, left)) if *left > 0 && !(head && after.is_some()) => {
                    *left -= 1;
                    Some(after.map_or(0, |bytes| (body_at + bytes).min(response.len())))
                }
                _ => None,
            };
            let trickle = *self.behaviour.trickle.lock().unwrap();
            let stream = reader.get_mut();
            let mut send = |bytes: &[u8]| stream.write_all(bytes).and_then(|()| stream.flush()).is_ok();
            if let Some(sent) = hangs {
                if send(&response[..sent]) {
                    self.behaviour.hanging.fetch_add(1, Ordering::SeqCst);
                    // until the client closes the connection
                    let _ = std::io::copy(&mut reader, &mut std::io::sink());
                    self.behaviour.hanging.fetch_sub(1, Ordering::SeqCst);
                }
                return;
            }
            let sent = match trickle {
                None => send(&response),
                Some((piece, wait)) => {
                    send(&response[..body_at])
                        && response[body_at..].chunks(piece).all(|bytes| {
                            std::thread::sleep(std::time::Duration::from_millis(wait));
                            send(bytes)
                        })
                }
            };
            if !sent {
                return;
            }
        }
    }

    /// An S3 answer: `status` with an `<Error>` of `code`, and `extra` headers.
    fn s3_error(status: &str, code: &str, extra: &str, region: &str) -> Vec<u8> {
        let region = if region.is_empty() {
            String::new()
        } else {
            format!("<Region>{region}</Region>")
        };
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Error><Code>{code}</Code><Message>{code} \
                            &amp; more</Message>{region}<RequestId>1</RequestId></Error>"
        );
        let mut response = format!("HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        response.extend_from_slice(body.as_bytes());
        response
    }

    /// With credentials set, the refusal of a request whose signature is not theirs; `None` to let it through.
    fn check_signature(
        &self,
        method: &str,
        target: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Option<Vec<u8>> {
        let credentials = self.behaviour.credentials.lock().unwrap().clone()?;
        let header = |name: &str| {
            headers
                .iter()
                .find(|(key, _)| key == name)
                .map_or("", |(_, value)| value.as_str())
        };
        let refuse = || Some(Self::s3_error("403 Forbidden", "SignatureDoesNotMatch", "", ""));
        let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let hmac = |key: &[u8], data: &str| {
            ring::hmac::sign(&ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key), data.as_bytes())
                .as_ref()
                .to_vec()
        };
        if target.contains("X-Amz-Signature=") {
            let (path, query) = target.split_once('?')?;
            let (signature, mut query): (Vec<&str>, Vec<&str>) =
                query.split('&').partition(|p| p.starts_with("X-Amz-Signature="));
            query.sort_unstable();
            let parameter = |name: &str| {
                let found = query.iter().find_map(|p| p.strip_prefix(&format!("{name}=")));
                found.map(percent_decode).unwrap_or_default()
            };
            let credential = parameter("X-Amz-Credential");
            let Some((key_id, scope)) = credential.split_once('/') else {
                return refuse();
            };
            let parts: Vec<&str> = scope.split('/').collect();
            if key_id != credentials.key_id || parts.len() != 4 || parts[1] != credentials.region {
                return refuse();
            }
            let canonical = format!(
                "{method}\n{path}\n{}\nhost:{}\n\nhost\nUNSIGNED-PAYLOAD",
                query.join("&"),
                header("host")
            );
            let hash = hex(ring::digest::digest(&ring::digest::SHA256, canonical.as_bytes()).as_ref());
            let signed_at = parameter("X-Amz-Date");
            let mut key = hmac(format!("AWS4{}", credentials.secret).as_bytes(), parts[0]);
            for part in &parts[1..] {
                key = hmac(&key, part);
            }
            let expected = hex(&hmac(&key, &format!("AWS4-HMAC-SHA256\n{signed_at}\n{scope}\n{hash}")));
            if signature != [format!("X-Amz-Signature={expected}")] {
                return refuse();
            }
            let seconds = |stamp: &str| {
                let at = |from: usize, to: usize| stamp.get(from..to).and_then(|n| n.parse::<u64>().ok());
                Some((
                    stamp.get(..8)?.to_string(),
                    at(9, 11)? * 3600 + at(11, 13)? * 60 + at(13, 15)?,
                ))
            };
            let lifetime = parameter("X-Amz-Expires").parse::<u64>().unwrap_or(0);
            let (then, now) = (seconds(&signed_at)?, seconds(&crate::s3::auth::now_stamps().1)?);
            // over midnight, the day is not compared
            if then.0 == now.0 && now.1 > then.1 + lifetime {
                return Some(Self::s3_error("403 Forbidden", "AccessDenied", "", ""));
            }
            self.behaviour.presigned.fetch_add(1, Ordering::SeqCst);
            return None;
        }
        // as S3, which denies who did not sign before it looks at the rest
        let authorization = header("authorization");
        let Some(rest) = authorization.strip_prefix("AWS4-HMAC-SHA256 Credential=") else {
            return Some(Self::s3_error("403 Forbidden", "AccessDenied", "", ""));
        };
        if header("x-amz-content-sha256") != hex(ring::digest::digest(&ring::digest::SHA256, body).as_ref()) {
            return Some(Self::s3_error("400 Bad Request", "XAmzContentSHA256Mismatch", "", ""));
        }
        let mut parts = rest.split(", ");
        let credential = parts.next()?;
        let signed = parts.next()?.strip_prefix("SignedHeaders=")?;
        let signature = parts.next()?.strip_prefix("Signature=")?;
        let scope: Vec<&str> = credential.split('/').collect();
        if scope.len() != 5 || scope[0] != credentials.key_id {
            if let Some(code) = self.behaviour.stale_key_code.lock().unwrap().as_deref() {
                return Some(Self::s3_error("400 Bad Request", code, "", ""));
            }
            return Some(Self::s3_error("403 Forbidden", "InvalidAccessKeyId", "", ""));
        }
        if scope[2] != credentials.region {
            self.behaviour.wrong_region_answers.fetch_add(1, Ordering::SeqCst);
            return Some(Self::s3_error(
                "400 Bad Request",
                "AuthorizationHeaderMalformed",
                &format!("x-amz-bucket-region: {}\r\n", credentials.region),
                &credentials.region,
            ));
        }
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let mut query: Vec<&str> = query.split('&').filter(|p| !p.is_empty()).collect();
        query.sort_unstable();
        let mut canonical = format!("{method}\n{path}\n{}", query.join("&"));
        // S3 signs a value with its runs of blanks made one space
        for name in signed.split(';') {
            let value = header(name)
                .split([' ', '\t'])
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>();
            canonical += &format!("\n{name}:{}", value.join(" "));
        }
        canonical += &format!("\n\n{signed}\n{}", header("x-amz-content-sha256"));
        let hash = ring::digest::digest(&ring::digest::SHA256, canonical.as_bytes());
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{}\n{}\n{}",
            header("x-amz-date"),
            scope[1..].join("/"),
            hex(hash.as_ref())
        );
        let mut key = hmac(format!("AWS4{}", credentials.secret).as_bytes(), scope[1]);
        for part in &scope[2..] {
            key = hmac(&key, part);
        }
        if hex(&hmac(&key, &string_to_sign)) != signature {
            return refuse();
        }
        None
    }

    /// `ListObjectsV2` of the bucket `bucket_path` (`/bucket/`): the keys under the prefix, a page at a time; with
    /// `delimiter=/`, the "directories" just below the prefix as common prefixes, in the same pages.
    fn list(&self, bucket_path: &str, query: &str) -> Vec<u8> {
        let b = &self.behaviour;
        b.lists.fetch_add(1, Ordering::SeqCst);
        let in_flight = b.lists_in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        b.most_lists_in_flight.fetch_max(in_flight, Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(
            b.list_delay_ms.load(Ordering::SeqCst) as u64
        ));
        let response = self.list_page(bucket_path, query);
        b.lists_in_flight.fetch_sub(1, Ordering::SeqCst);
        response
    }

    fn list_page(&self, bucket_path: &str, query: &str) -> Vec<u8> {
        let parameter = |name: &str| {
            query
                .split('&')
                .find_map(|p| p.strip_prefix(&format!("{name}=")))
                .map(percent_decode)
                .unwrap_or_default()
        };
        let bucket = format!("{}/", bucket_path.trim_end_matches('/'));
        let prefix = parameter("prefix");
        if let Some((throttled, left)) = &mut *self.behaviour.throttle_prefix.lock().unwrap()
            && *throttled == prefix
            && *left > 0
        {
            *left -= 1;
            return Self::s3_error("503 Slow Down", "SlowDown", "", "");
        }
        let start: usize = parameter("continuation-token").parse().unwrap_or(0);
        let keys: Vec<(String, usize)> = self
            .files
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(path, data)| Some((path.strip_prefix(&bucket)?.to_string(), data.len())))
            .filter(|(key, _)| key.starts_with(&prefix))
            .collect();
        // a key, or (with no size) a common prefix
        let mut keys: Vec<(String, Option<usize>)> = if parameter("delimiter") == "/" {
            let mut entries: Vec<(String, Option<usize>)> = Vec::new();
            for (key, size) in keys {
                match key[prefix.len()..].find('/') {
                    Some(slash) => {
                        let directory = key[..prefix.len() + slash + 1].to_string();
                        if !entries.iter().any(|(name, size)| size.is_none() && *name == directory) {
                            entries.push((directory, None));
                        }
                    }
                    None => entries.push((key, Some(size))),
                }
            }
            entries
        } else {
            keys.into_iter().map(|(key, size)| (key, Some(size))).collect()
        };
        keys.sort();
        let after = parameter("start-after");
        let start = if after.is_empty() || self.behaviour.ignore_start_after.load(Ordering::SeqCst) {
            start
        } else {
            keys.partition_point(|(key, _)| *key <= after)
        };
        let page = match self.behaviour.list_page_size.load(Ordering::SeqCst) {
            0 => keys.len(),
            size => size,
        };
        let end = (start + page).min(keys.len());
        let mut body = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ListBucketResult \
                                     xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
        );
        for (key, size) in &keys[start.min(end)..end] {
            let etag = self.etag(&format!("{bucket}{key}")).replace('"', "&quot;");
            let key = key.replace(' ', "%20");
            body += &match size {
                Some(size) => format!(
                    "<Contents><Key>{key}</Key><LastModified>2015-10-21T07:28:00.000Z</LastModified>\
                     <Size>{size}</Size><ETag>{etag}</ETag></Contents>"
                ),
                None => format!("<CommonPrefixes><Prefix>{key}</Prefix></CommonPrefixes>"),
            };
        }
        if end < keys.len() {
            body += &format!("<IsTruncated>true</IsTruncated><NextContinuationToken>{end}</NextContinuationToken>");
        }
        body += "</ListBucketResult>";
        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(body.as_bytes());
        response
    }

    /// A PUT, POST or DELETE: of an object, or of a multipart upload.
    fn write(&self, method: &str, target: &str, headers: &[(String, String)], body: Vec<u8>) -> Vec<u8> {
        let b = &self.behaviour;
        let respond = |status: &str, extra: &str, body: &str| {
            let mut response =
                format!("HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\n\r\n", body.len()).into_bytes();
            response.extend_from_slice(body.as_bytes());
            response
        };
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let path = percent_decode(path);
        let parameter = |name: &str| {
            query
                .split('&')
                .find_map(|p| {
                    p.strip_prefix(&format!("{name}="))
                        .or_else(|| (p == name).then_some(""))
                })
                .map(percent_decode)
        };
        let no_upload = || Self::s3_error("404 Not Found", "NoSuchUpload", "", "");
        if method == "POST" && parameter("delete").is_some() {
            return self.bulk_delete(&path, headers, &body);
        }
        let delay = b.part_delay_ms.load(Ordering::SeqCst);
        if method == "PUT" && parameter("partNumber").is_some() && delay > 0 {
            let now = b.parts_in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            b.most_parts_in_flight.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(delay as u64));
            b.parts_in_flight.fetch_sub(1, Ordering::SeqCst);
        }
        let mut uploads = b.uploads.lock().unwrap();
        match (
            method,
            parameter("uploads"),
            parameter("uploadId"),
            parameter("partNumber"),
        ) {
            ("POST", Some(_), _, _) => {
                let id = format!(
                    "upload/{}",
                    uploads.len() + b.completed_uploads.load(Ordering::SeqCst) + 1000
                );
                uploads.insert(id.clone(), (path.clone(), BTreeMap::new()));
                respond(
                    "200 OK",
                    "",
                    &format!(
                        "<?xml version=\"1.0\"?><InitiateMultipartUploadResult><Key>{path}</Key>\
                         <UploadId>{id}</UploadId></InitiateMultipartUploadResult>"
                    ),
                )
            }
            ("PUT", _, Some(id), Some(number)) => {
                let number: u64 = number.parse().unwrap_or(0);
                if b.refuse_part.load(Ordering::SeqCst) as u64 == number {
                    return Self::s3_error("403 Forbidden", "AccessDenied", "", "");
                }
                let Some((_, parts)) = uploads.get_mut(&id) else {
                    return no_upload();
                };
                parts.insert(number, body);
                respond("200 OK", &format!("ETag: \"part{number}\"\r\n"), "")
            }
            ("POST", _, Some(id), _) => {
                let Some((object, parts)) = uploads.remove(&id) else {
                    return no_upload();
                };
                let request = String::from_utf8_lossy(&body);
                let named: Vec<String> = request
                    .split("<ETag>")
                    .skip(1)
                    .filter_map(|rest| Some(rest.split_once("</ETag>")?.0.to_string()))
                    .collect();
                let expected: Vec<String> = parts.keys().map(|number| format!("\"part{number}\"")).collect();
                if named != expected || parts.keys().copied().ne(1..=parts.len() as u64) {
                    return Self::s3_error("400 Bad Request", "InvalidPart", "", "");
                }
                if parts.values().rev().skip(1).any(|part| part.len() < 5 << 20) {
                    return Self::s3_error("400 Bad Request", "EntityTooSmall", "", "");
                }
                self.store(object, parts.into_values().flatten().collect());
                b.completed_uploads.fetch_add(1, Ordering::SeqCst);
                respond(
                    "200 OK",
                    "",
                    "<CompleteMultipartUploadResult><ETag>\"whole\"</ETag></CompleteMultipartUploadResult>",
                )
            }
            ("DELETE", _, Some(id), _) => {
                if uploads.remove(&id).is_none() {
                    return no_upload();
                }
                b.aborted_uploads.fetch_add(1, Ordering::SeqCst);
                respond("204 No Content", "", "")
            }
            ("PUT", None, None, None) => {
                b.object_puts.fetch_add(1, Ordering::SeqCst);
                let version = self.store(path, body);
                respond(
                    "200 OK",
                    &format!("ETag: \"v1\"\r\nx-amz-version-id: v{version}\r\n"),
                    "",
                )
            }
            ("DELETE", None, None, None) => {
                b.deletes.fetch_add(1, Ordering::SeqCst);
                self.files.lock().unwrap().remove(&path);
                respond("204 No Content", "", "")
            }
            _ => Self::s3_error("400 Bad Request", "InvalidRequest", "", ""),
        }
    }

    /// `DeleteObjects` of the bucket at `bucket_path` (`/bucket/`): the keys the body names removed, quietly.
    fn bulk_delete(&self, bucket_path: &str, headers: &[(String, String)], body: &[u8]) -> Vec<u8> {
        use md5::Digest as _;
        let sent = headers
            .iter()
            .find(|(name, _)| name == "content-md5")
            .map(|(_, value)| value.as_str());
        let expected = {
            let digest = md5::Md5::digest(body);
            const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut text = String::new();
            for chunk in digest.chunks(3) {
                let triple = (u32::from(chunk[0]) << 16)
                    | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
                    | u32::from(*chunk.get(2).unwrap_or(&0));
                for index in 0..4 {
                    text.push(if index <= chunk.len() {
                        ALPHABET[(triple >> (18 - 6 * index) & 63) as usize] as char
                    } else {
                        '='
                    });
                }
            }
            text
        };
        match sent {
            None => return Self::s3_error("400 Bad Request", "MissingContentMD5", "", ""),
            Some(sent) if sent != expected => return Self::s3_error("400 Bad Request", "BadDigest", "", ""),
            Some(_) => {}
        }
        let request = String::from_utf8_lossy(body);
        let keys: Vec<String> = request
            .split("<Key>")
            .skip(1)
            .filter_map(|rest| {
                Some(
                    rest.split_once("</Key>")?
                        .0
                        .replace("&lt;", "<")
                        .replace("&gt;", ">")
                        .replace("&amp;", "&"),
                )
            })
            .collect();
        if keys.len() > 1000 {
            return Self::s3_error("400 Bad Request", "MalformedXML", "", "");
        }
        self.behaviour.bulk_deletes.lock().unwrap().push(keys.len());
        let refused = self.behaviour.refuse_delete.lock().unwrap().clone();
        let mut errors = String::new();
        let mut files = self.files.lock().unwrap();
        for key in keys {
            let path = format!("{bucket_path}{key}");
            if refused.as_deref() == Some(path.as_str()) {
                errors += &format!(
                    "<Error><Key>{key}</Key><Code>AccessDenied</Code><Message>Access Denied</Message></Error>"
                );
            } else {
                files.remove(&path);
            }
        }
        let answer = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">{errors}</DeleteResult>"
        );
        let mut response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", answer.len()).into_bytes();
        response.extend_from_slice(answer.as_bytes());
        response
    }

    fn answer(&self, head: bool, path: &str, range: Option<(usize, usize)>, conditions: &Conditions<'_>) -> Vec<u8> {
        let b = &self.behaviour;
        let status_only = |status: &str| format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n").into_bytes();
        if b.fail_next
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return status_only("503 Service Unavailable");
        }
        if let Some(status) = b.refuse_paths.lock().unwrap().get(path) {
            return if status.is_empty() {
                Vec::new()
            } else {
                status_only(status)
            };
        }
        if !head
            && let Some((start, _)) = range
            && let Some((bytes, retry_after, left)) = &mut *b.throttle_range.lock().unwrap()
            && bytes.contains(&start)
            && *left > 0
        {
            *left -= 1;
            b.throttled.fetch_add(1, Ordering::SeqCst);
            let retry_after = format!("Retry-After: {retry_after}\r\n");
            return Self::s3_error("503 Slow Down", "SlowDown", &retry_after, "");
        }
        if head
            && let Some((status, headers, left)) = &mut *b.refuse_heads.lock().unwrap()
            && *left > 0
        {
            *left -= 1;
            return format!("HTTP/1.1 {status}\r\n{headers}Content-Length: 0\r\n\r\n").into_bytes();
        }
        if head && b.refuse_head.load(Ordering::SeqCst) {
            return status_only("405 Method Not Allowed");
        }
        let Some(current) = self.files.lock().unwrap().get(path).cloned() else {
            return status_only("404 Not Found");
        };
        let (version, data) = {
            let versions = b.versions.lock().unwrap();
            let history = versions.get(path);
            match conditions.version_id {
                None => (history.map_or(1, Vec::len), current),
                Some(id) => {
                    let wanted = id.strip_prefix('v').and_then(|number| number.parse::<usize>().ok());
                    match wanted.and_then(|number| Some((number, history?.get(number.checked_sub(1)?)?.clone()))) {
                        Some(found) => found,
                        None => return Self::s3_error("404 Not Found", "NoSuchVersion", "", ""),
                    }
                }
            }
        };
        let data = &data;
        if conditions
            .generation_match
            .is_some_and(|wanted| wanted != version.to_string())
        {
            return status_only("412 Precondition Failed");
        }
        let short = range.is_some() && b.short_ranges.load(Ordering::SeqCst);
        let if_match = conditions.if_match.filter(|_| !short);
        let etag = self.etag(path);
        if let Some(wanted) = if_match
            && wanted != etag
            && !b.ignore_if_match.load(Ordering::SeqCst)
        {
            return status_only("412 Precondition Failed");
        }
        let validators = if short {
            "Last-Modified: Wed, 21 Oct 2015 07:28:00 GMT\r\n".to_string()
        } else if b.no_validators.load(Ordering::SeqCst) {
            String::new()
        } else {
            format!("ETag: {etag}\r\nLast-Modified: Wed, 21 Oct 2015 07:28:00 GMT\r\n")
        };
        let mut common = format!(
            "{validators}Accept-Ranges: bytes\r\nx-amz-version-id: v{version}\r\nx-goog-generation: {version}\r\n"
        );
        if let Some(cache_control) = &*b.cache_control.lock().unwrap() {
            common += &format!("Cache-Control: {cache_control}\r\n");
        }
        let (status, body, extra) = match range {
            Some((start, end)) if !b.ignore_ranges.load(Ordering::SeqCst) && start < data.len() => {
                let end = end.min(data.len() - 1);
                if short {
                    let half = start + (end - start).div_ceil(2);
                    return {
                        let mut response = format!(
                            "HTTP/1.1 206 Partial Content\r\n{common}Content-Range: bytes {start}-{}/{}\r\n\
                             Content-Length: {}\r\n\r\n",
                            half.max(start + 1) - 1,
                            data.len(),
                            half - start
                        )
                        .into_bytes();
                        if !head {
                            b.body_bytes.fetch_add(half - start, Ordering::SeqCst);
                            response.extend_from_slice(&data[start..half]);
                        }
                        response
                    };
                }
                (
                    "206 Partial Content",
                    &data[start..=end],
                    format!("Content-Range: bytes {start}-{end}/{}\r\n", data.len()),
                )
            }
            Some(_) if !b.ignore_ranges.load(Ordering::SeqCst) => {
                return status_only("416 Range Not Satisfiable");
            }
            _ => ("200 OK", &data[..], String::new()),
        };
        if !head && b.chunked.load(Ordering::SeqCst) {
            b.body_bytes.fetch_add(body.len(), Ordering::SeqCst);
            let mut response =
                format!("HTTP/1.1 {status}\r\n{common}{extra}Transfer-Encoding: chunked\r\n\r\n").into_bytes();
            for chunk in body.chunks(1000) {
                response.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
                response.extend_from_slice(chunk);
                response.extend_from_slice(b"\r\n");
            }
            response.extend_from_slice(b"0\r\n\r\n");
            return response;
        }
        let mut response = format!(
            "HTTP/1.1 {status}\r\n{common}{extra}Content-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        if !head {
            b.body_bytes.fetch_add(body.len(), Ordering::SeqCst);
            response.extend_from_slice(body);
        }
        response
    }
}

/// What a read asks of the version it gets.
struct Conditions<'a> {
    /// `If-Match`
    if_match: Option<&'a str>,
    /// `x-goog-if-generation-match`
    generation_match: Option<&'a str>,
    /// `versionId`
    version_id: Option<&'a str>,
}

/// `%XX` decoded.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut result = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&text[i + 1..i + 3], 16)
        {
            result.push(byte);
            i += 3;
        } else {
            result.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&result).into_owned()
}

/// An HTTP proxy for tests: it passes a plain request on as it came (the server takes the absolute form), opens a
/// tunnel for `CONNECT`, and with [`TestProxy::credentials`] set refuses a connection whose first request lacks them
/// (407). It keeps the head of the first request of each connection.
#[derive(Debug, Clone)]
pub struct TestProxy {
    pub port: u16,
    /// `user:password` a connection's first request must carry as Basic authentication
    pub credentials: Arc<Mutex<Option<String>>>,
    /// the head (request line and headers) of the first request of each connection
    pub requests: Arc<Mutex<Vec<String>>>,
}

impl TestProxy {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
        let proxy = Self {
            port: listener.local_addr().unwrap().port(),
            credentials: Arc::default(),
            requests: Arc::default(),
        };
        let shared = proxy.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let shared = shared.clone();
                std::thread::spawn(move || shared.serve(stream));
            }
        });
        proxy
    }

    /// `http_proxy` for it.
    pub fn address(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    fn serve(&self, client: std::net::TcpStream) {
        let mut reader = BufReader::new(client.try_clone().unwrap());
        let mut head = String::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            head += &line;
            if line == "\r\n" {
                break;
            }
        }
        self.requests.lock().unwrap().push(head.clone());
        let mut client = client;
        if let Some(credentials) = &*self.credentials.lock().unwrap() {
            let expected = format!(
                "proxy-authorization: basic {}",
                crate::client::base64(credentials.as_bytes())
            );
            if !head.lines().any(|line| line.eq_ignore_ascii_case(&expected)) {
                let _ = client.write_all(
                    b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                return;
            }
        }
        let mut words = head.split_whitespace();
        let (Some(method), Some(target)) = (words.next(), words.next()) else {
            return;
        };
        let authority = if method == "CONNECT" {
            target.to_string()
        } else {
            let Some((_, rest)) = target.split_once("://") else {
                return;
            };
            rest.split('/').next().unwrap_or_default().to_string()
        };
        let Ok(server) = std::net::TcpStream::connect(&authority) else {
            let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n");
            return;
        };
        let mut upstream = server.try_clone().unwrap();
        if method == "CONNECT" {
            let _ = client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n");
        } else {
            let _ = upstream.write_all(head.as_bytes());
        }
        // what the client sends after, as it comes; and what the server sends, back
        let mut downstream = client.try_clone().unwrap();
        let mut server = server;
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut server, &mut downstream);
            let _ = downstream.shutdown(std::net::Shutdown::Both);
        });
        let _ = std::io::copy(&mut reader, &mut upstream);
        let _ = upstream.shutdown(std::net::Shutdown::Both);
    }
}
