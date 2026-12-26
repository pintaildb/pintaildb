//! A small Azure Storage account for tests, on 127.0.0.1, path-style as Azurite is (`/<account>/<container>/...`):
//! Blob Storage (properties, range reads, `List Blobs` in pages, blocks and block lists, deletes) and ADLS Gen2
//! (properties, `List Paths` in pages, create, append, flush, delete) over the same files, Microsoft Entra ID's
//! token endpoint (`/<tenant>/oauth2/v2.0/token`) and a managed identity endpoint (`/msi`). It checks every
//! request's Shared Key signature (Azurite's well-known key) or bearer token; containers in `public` may be read
//! anonymously.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub const ACCOUNT: &str = "devstoreaccount1";
pub const KEY: &str = "Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==";
/// The client secret the token endpoint takes.
pub const CLIENT_SECRET: &str = "the-secret";

/// The account's state, and what was asked of it.
#[derive(Debug, Default)]
pub struct State {
    /// by `container/path`
    pub files: BTreeMap<String, Vec<u8>>,
    /// `container/path` of each directory (ADLS Gen2)
    pub directories: BTreeSet<String>,
    /// staged blocks by `container/path`, then block id
    pub blocks: HashMap<String, HashMap<String, Vec<u8>>>,
    /// appended, not yet flushed, by `container/path`
    pub appended: HashMap<String, Vec<u8>>,
    pub public: BTreeSet<String>,
    /// what every request for a file gets, status and error code, by `container/path`
    pub refused: BTreeMap<String, (&'static str, &'static str)>,
    /// the account's key in base64, where it is no longer [`KEY`]
    pub key: Option<String>,
    /// tokens the endpoints gave
    pub tokens: BTreeSet<String>,
    /// each request: method, path and query, authorization scheme
    pub log: Vec<(String, String, String)>,
}

#[derive(Debug, Clone)]
pub struct TestServer {
    pub port: u16,
    pub state: Arc<Mutex<State>>,
    /// the names a page of a listing holds at most
    pub page_size: Arc<AtomicUsize>,
    pub token_requests: Arc<AtomicUsize>,
}

struct Request {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn query(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(byte) = text.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn answer(status: &str, headers: &[(&str, String)], body: &[u8], head: bool) -> Vec<u8> {
    let mut text = format!("HTTP/1.1 {status}\r\n");
    for (name, value) in headers {
        text += &format!("{name}: {value}\r\n");
    }
    text += &format!("Content-Length: {}\r\n\r\n", body.len());
    let mut bytes = text.into_bytes();
    if !head {
        bytes.extend_from_slice(body);
    }
    bytes
}

fn blob_error(status: &str, code: &str, head: bool) -> Vec<u8> {
    let reason = status.split_once(' ').map_or("", |(_, reason)| reason);
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><Error><Code>{code}</Code><Message>{reason}</Message></Error>"
    );
    answer(status, &[("x-ms-error-code", code.to_string())], body.as_bytes(), head)
}

const DATE: &str = "Tue, 08 Dec 2026 10:00:00 GMT";

fn etag(data: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, data);
    format!(
        "\"0x{}\"",
        digest.as_ref()[..8]
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<String>()
    )
}

impl TestServer {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
        let server = Self {
            port: listener.local_addr().unwrap().port(),
            state: Arc::default(),
            page_size: Arc::new(AtomicUsize::new(1000)),
            token_requests: Arc::default(),
        };
        let shared = server.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let shared = shared.clone();
                std::thread::spawn(move || shared.serve(stream));
            }
        });
        server
    }

    /// `http://127.0.0.1:<port>`
    pub fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// A connection string with the account's key, its Blob and DFS endpoints this server.
    pub fn connection_string(&self) -> String {
        format!(
            "DefaultEndpointsProtocol=http;AccountName={ACCOUNT};AccountKey={KEY};BlobEndpoint={0}/{ACCOUNT};\
             DfsEndpoint={0}/{ACCOUNT};",
            self.origin()
        )
    }

    pub fn put(&self, container: &str, path: &str, data: Vec<u8>) {
        self.state
            .lock()
            .unwrap()
            .files
            .insert(format!("{container}/{path}"), data);
    }

    pub fn file(&self, container: &str, path: &str) -> Option<Vec<u8>> {
        self.state
            .lock()
            .unwrap()
            .files
            .get(&format!("{container}/{path}"))
            .cloned()
    }

    pub fn make_public(&self, container: &str) {
        self.state.lock().unwrap().public.insert(container.to_string());
    }

    /// The requests so far (method, path and query, authorization scheme), and none from now on.
    pub fn take_log(&self) -> Vec<(String, String, String)> {
        std::mem::take(&mut self.state.lock().unwrap().log)
    }

    fn serve(&self, stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut stream = stream;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let mut parts = line.split_whitespace();
            let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
                return;
            };
            // a proxy passes the target on whole
            let target = target.strip_prefix(&self.origin()).unwrap_or(target);
            let (method, target) = (method.to_string(), target.to_string());
            let mut headers = Vec::new();
            let mut length = 0usize;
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
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap_or(0);
                    }
                    headers.push((name.trim().to_string(), value.trim().to_string()));
                }
            }
            let mut body = vec![0; length];
            if std::io::Read::read_exact(&mut reader, &mut body).is_err() {
                return;
            }
            let (path, query) = target.split_once('?').unwrap_or((&target, ""));
            let request = Request {
                method,
                path: decode(path),
                query: query
                    .split('&')
                    .filter(|pair| !pair.is_empty())
                    .map(|pair| {
                        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                        (decode(name), decode(value))
                    })
                    .collect(),
                target: target.clone(),
                headers,
                body,
            };
            let response = self.handle(&request);
            if stream.write_all(&response).is_err() {
                return;
            }
        }
    }

    /// The authorization scheme of the request, or the refusal.
    fn authorize(&self, request: &Request, container: &str) -> Result<String, Vec<u8>> {
        let head = request.method == "HEAD";
        let Some(authorization) = request.header("authorization") else {
            let state = self.state.lock().unwrap();
            let readable = matches!(request.method.as_str(), "GET" | "HEAD") && state.public.contains(container);
            return if readable {
                Ok("anonymous".into())
            } else {
                Err(blob_error(
                    "401 Server failed to authenticate the request. Please refer to the information in the www-authenticate header.",
                    "NoAuthenticationInformation",
                    head,
                ))
            };
        };
        if let Some(token) = authorization.strip_prefix("Bearer ") {
            return if self.state.lock().unwrap().tokens.contains(token) {
                Ok("bearer".into())
            } else {
                Err(blob_error(
                    "401 Server failed to authenticate the request.",
                    "InvalidAuthenticationInfo",
                    head,
                ))
            };
        }
        let headers: Vec<(String, String)> = request.headers.clone();
        let url = format!("{}{}", self.origin(), request.target);
        let method = match request.method.as_str() {
            "HEAD" => pintaildb_httpfs::client::Method::Head,
            "GET" => pintaildb_httpfs::client::Method::Get,
            "PUT" => pintaildb_httpfs::client::Method::Put,
            "POST" => pintaildb_httpfs::client::Method::Post,
            "PATCH" => pintaildb_httpfs::client::Method::Patch,
            _ => pintaildb_httpfs::client::Method::Delete,
        };
        let key = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            self.state.lock().unwrap().key.as_deref().unwrap_or(KEY),
        )
        .unwrap();
        let expected = crate::rest::shared_key_authorization(method, &url, &headers, ACCOUNT, &key);
        if authorization == expected {
            Ok("sharedkey".into())
        } else {
            Err(blob_error(
                "403 Server failed to authenticate the request. Make sure the value of the Authorization header is formed correctly including the signature.",
                "AuthorizationFailure",
                head,
            ))
        }
    }

    fn token(&self, client_id: &str) -> Vec<u8> {
        self.token_requests.fetch_add(1, Ordering::SeqCst);
        let token = format!("token-{client_id}-{}", self.token_requests.load(Ordering::SeqCst));
        self.state.lock().unwrap().tokens.insert(token.clone());
        let body = format!(r#"{{"token_type":"Bearer","expires_in":3599,"access_token":"{token}"}}"#);
        answer(
            "200 OK",
            &[("Content-Type", "application/json".into())],
            body.as_bytes(),
            false,
        )
    }

    fn handle(&self, request: &Request) -> Vec<u8> {
        let head = request.method == "HEAD";
        // Entra ID
        if request.method == "POST" && request.path.ends_with("/oauth2/v2.0/token") {
            let form: HashMap<String, String> = String::from_utf8_lossy(&request.body)
                .split('&')
                .filter_map(|pair| pair.split_once('=').map(|(k, v)| (decode(k), decode(v))))
                .collect();
            let client_id = form.get("client_id").cloned().unwrap_or_default();
            let good = form.get("client_secret").is_some_and(|secret| secret == CLIENT_SECRET)
                || form
                    .get("client_assertion")
                    .is_some_and(|assertion| assertion.split('.').count() == 3);
            return if good
                && form
                    .get("scope")
                    .is_some_and(|scope| scope == "https://storage.azure.com/.default")
            {
                self.token(&client_id)
            } else {
                let body = r#"{"error":"invalid_client","error_description":"AADSTS7000215: Invalid client secret provided."}"#;
                answer("401 Unauthorized", &[], body.as_bytes(), false)
            };
        }
        if request.path == "/msi" {
            return if request.header("x-identity-header").is_some() {
                self.token(request.query("client_id").unwrap_or("system"))
            } else {
                answer("400 Bad Request", &[], b"{}", false)
            };
        }
        let Some(rest) = request.path.strip_prefix(&format!("/{ACCOUNT}/")) else {
            return blob_error("400 Bad Request", "InvalidUri", head);
        };
        let (container, name) = rest.split_once('/').unwrap_or((rest, ""));
        let scheme = match self.authorize(request, container) {
            Ok(scheme) => scheme,
            Err(refusal) => return refusal,
        };
        self.state
            .lock()
            .unwrap()
            .log
            .push((request.method.clone(), request.target.clone(), scheme));
        let key = format!("{container}/{name}");
        let mut state = self.state.lock().unwrap();
        if let Some((status, code)) = state.refused.get(&key) {
            return blob_error(status, code, head);
        }
        match (
            request.method.as_str(),
            request.query("comp"),
            request.query("resource"),
            request.query("action"),
        ) {
            ("GET", Some("list"), _, _) => self.list_blobs(&state, container, request),
            ("GET", _, Some("filesystem"), _) => self.list_paths(&state, container, request),
            ("HEAD", ..) => {
                if let Some(data) = state.files.get(&key) {
                    answer(
                        "200 OK",
                        &[
                            ("ETag", etag(data)),
                            ("Last-Modified", DATE.into()),
                            ("x-ms-resource-type", "file".into()),
                        ],
                        // a HEAD's Content-Length is the body's it would have
                        data,
                        true,
                    )
                } else if state.directories.contains(&key) {
                    answer(
                        "200 OK",
                        &[
                            ("ETag", "\"0xD\"".into()),
                            ("Last-Modified", DATE.into()),
                            ("x-ms-resource-type", "directory".into()),
                        ],
                        b"",
                        true,
                    )
                } else {
                    blob_error("404 The specified blob does not exist.", "BlobNotFound", true)
                }
            }
            ("GET", ..) => {
                let Some(data) = state.files.get(&key) else {
                    return blob_error("404 The specified blob does not exist.", "BlobNotFound", false);
                };
                let range = request.header("x-ms-range").and_then(|range| {
                    let (a, b) = range.strip_prefix("bytes=")?.split_once('-')?;
                    Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?))
                });
                match range {
                    Some((start, end)) if start < data.len() => {
                        let end = end.min(data.len() - 1);
                        answer(
                            "206 Partial Content",
                            &[("ETag", etag(data))],
                            &data[start..=end],
                            false,
                        )
                    }
                    Some(_) => blob_error(
                        "416 The range specified is invalid for the current size of the resource.",
                        "InvalidRange",
                        false,
                    ),
                    None => answer("200 OK", &[("ETag", etag(data))], data, false),
                }
            }
            ("PUT", Some("block"), ..) => {
                let id = request.query("blockid").unwrap_or_default().to_string();
                state.blocks.entry(key).or_default().insert(id, request.body.clone());
                answer("201 Created", &[], b"", false)
            }
            ("PUT", Some("blocklist"), ..) => {
                let body = String::from_utf8_lossy(&request.body).into_owned();
                let ids: Vec<&str> = body
                    .split("<Latest>")
                    .skip(1)
                    .filter_map(|part| part.split_once("</Latest>").map(|(id, _)| id))
                    .collect();
                let staged = state.blocks.remove(&key).unwrap_or_default();
                let mut data = Vec::new();
                for id in ids {
                    let Some(block) = staged.get(id).cloned() else {
                        return blob_error("400 The specified block list is invalid.", "InvalidBlockList", false);
                    };
                    data.extend(block);
                }
                // committed blocks stay usable for a later block list, as Azure keeps them
                state.blocks.insert(key.clone(), staged);
                let tag = etag(&data);
                state.files.insert(key, data);
                answer(
                    "201 Created",
                    &[("ETag", tag), ("Last-Modified", DATE.into())],
                    b"",
                    false,
                )
            }
            ("PUT", _, Some(resource), _) => {
                if resource == "directory" {
                    state.directories.insert(key);
                } else {
                    state.files.insert(key.clone(), Vec::new());
                    state.appended.insert(key, Vec::new());
                }
                answer(
                    "201 Created",
                    &[("ETag", "\"0x0\"".into()), ("Last-Modified", DATE.into())],
                    b"",
                    false,
                )
            }
            ("PATCH", _, _, Some("append")) => {
                let position: usize = request
                    .query("position")
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(usize::MAX);
                let pending = state.appended.entry(key).or_default();
                if position != pending.len() {
                    let body =
                        r#"{"error":{"code":"InvalidFlushPosition","message":"The uploaded data is not contiguous."}}"#;
                    return answer(
                        "400 The uploaded data is not contiguous.",
                        &[("x-ms-error-code", "InvalidFlushPosition".into())],
                        body.as_bytes(),
                        false,
                    );
                }
                pending.extend_from_slice(&request.body);
                answer("202 Accepted", &[], b"", false)
            }
            ("PATCH", _, _, Some("flush")) => {
                let position: usize = request
                    .query("position")
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(usize::MAX);
                let pending = state.appended.get(&key).cloned().unwrap_or_default();
                if position != pending.len() {
                    return answer(
                        "400 The uploaded data is not contiguous.",
                        &[("x-ms-error-code", "InvalidFlushPosition".into())],
                        b"",
                        false,
                    );
                }
                state.files.insert(key, pending);
                answer(
                    "200 OK",
                    &[("ETag", "\"0x1\"".into()), ("Last-Modified", DATE.into())],
                    b"",
                    false,
                )
            }
            ("DELETE", ..) => {
                if state.files.remove(&key).is_some() || state.directories.remove(&key) {
                    answer("202 Accepted", &[], b"", false)
                } else {
                    blob_error("404 The specified blob does not exist.", "BlobNotFound", false)
                }
            }
            _ => blob_error("400 Bad Request", "UnsupportedHttpVerb", head),
        }
    }

    fn page<T: Clone>(&self, items: &[T], marker: Option<&str>) -> (Vec<T>, String) {
        let start: usize = marker.and_then(|m| m.parse().ok()).unwrap_or(0);
        let size = self.page_size.load(Ordering::SeqCst).max(1);
        let end = (start + size).min(items.len());
        let next = if end < items.len() {
            end.to_string()
        } else {
            String::new()
        };
        (items[start.min(end)..end].to_vec(), next)
    }

    fn list_blobs(&self, state: &State, container: &str, request: &Request) -> Vec<u8> {
        let prefix = format!("{container}/{}", request.query("prefix").unwrap_or_default());
        // up to the delimiter after the prefix, if one is given; a name that ends there has no data
        let delimiter = request.query("delimiter").filter(|delimiter| !delimiter.is_empty());
        let mut names: Vec<(String, Option<Vec<u8>>)> = state
            .files
            .range(prefix.clone()..)
            .take_while(|(key, _)| key.starts_with(&prefix))
            .map(|(key, data)| {
                let end = delimiter.and_then(|delimiter| Some(key[prefix.len()..].find(delimiter)? + delimiter.len()));
                match end {
                    Some(end) => (key[container.len() + 1..prefix.len() + end].to_string(), None),
                    None => (key[container.len() + 1..].to_string(), Some(data.clone())),
                }
            })
            .collect();
        names.dedup();
        if names.is_empty()
            && !state.files.keys().any(|key| key.starts_with(&format!("{container}/")))
            && container == "missing"
        {
            return blob_error(
                "404 The specified container does not exist.",
                "ContainerNotFound",
                false,
            );
        }
        let (page, next) = self.page(&names, request.query("marker"));
        let mut xml = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><EnumerationResults><Blobs>");
        for (name, data) in page {
            let Some(data) = data else {
                xml += &format!(
                    "<BlobPrefix><Name>{}</Name></BlobPrefix>",
                    name.replace('&', "&amp;").replace('<', "&lt;")
                );
                continue;
            };
            xml += &format!(
                "<Blob><Name>{}</Name><Properties><Last-Modified>{DATE}</Last-Modified><Etag>{}</Etag>\
                 <Content-Length>{}</Content-Length></Properties></Blob>",
                name.replace('&', "&amp;").replace('<', "&lt;"),
                etag(&data),
                data.len()
            );
        }
        xml += &format!("</Blobs><NextMarker>{next}</NextMarker></EnumerationResults>");
        answer(
            "200 OK",
            &[("Content-Type", "application/xml".into())],
            xml.as_bytes(),
            false,
        )
    }

    fn list_paths(&self, state: &State, container: &str, request: &Request) -> Vec<u8> {
        let directory = request.query("directory").unwrap_or_default();
        let recursive = request.query("recursive") == Some("true");
        let base = if directory.is_empty() {
            format!("{container}/")
        } else {
            format!("{container}/{directory}/")
        };
        let mut paths: BTreeMap<String, Option<usize>> = BTreeMap::new();
        for (key, data) in &state.files {
            if let Some(rest) = key.strip_prefix(&base) {
                let name = key[container.len() + 1..].to_string();
                match rest.split_once('/') {
                    None => {
                        paths.insert(name, Some(data.len()));
                    }
                    Some((first, _)) => {
                        // a directory that has files is there, whether it was made or not
                        let dir = format!("{}{first}", &base[container.len() + 1..]);
                        paths.insert(dir, None);
                        if recursive {
                            paths.insert(name, Some(data.len()));
                        }
                    }
                }
            }
        }
        for key in &state.directories {
            if let Some(rest) = key.strip_prefix(&base)
                && (recursive || !rest.contains('/'))
            {
                paths.insert(key[container.len() + 1..].to_string(), None);
            }
        }
        let items: Vec<(String, Option<usize>)> = paths.into_iter().collect();
        let (page, next) = self.page(&items, request.query("continuation"));
        let json: Vec<serde_json::Value> = page
            .into_iter()
            .map(|(name, size)| match size {
                Some(size) => serde_json::json!({"name": name, "contentLength": size.to_string(), "lastModified": DATE, "etag": "0x5"}),
                None => serde_json::json!({"name": name, "isDirectory": "true", "contentLength": "0", "lastModified": DATE}),
            })
            .collect();
        let body = serde_json::json!({ "paths": json }).to_string();
        let mut headers = vec![("Content-Type", "application/json".to_string())];
        if !next.is_empty() {
            headers.push(("x-ms-continuation", next));
        }
        answer("200 OK", &headers, body.as_bytes(), false)
    }
}
