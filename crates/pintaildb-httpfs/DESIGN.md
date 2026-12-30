# pintaildb-httpfs: design

For people working on the crate. To use it, see [`README.md`](README.md).

The remote file systems of PintailDB and the HTTP client behind them. `HttpFileSystem` reads `http://` and
`https://` files; `S3FileSystem` reads and writes `s3://`, `s3a://`, `s3n://`, `gcs://`, `gs://` and `r2://`
objects, and those of the schemes `s3_url_scheme_aliases` names, as plain S3. With them every reader takes a URL (`SELECT * FROM 'https://.../t.parquet'`, `read_csv('s3://...')`, globs
over a bucket), `COPY ... TO 's3://...'` uploads, and `ATTACH 's3://...'` opens a database file read-only. The crate
also defines the `http_*`, `s3_*` and related settings (`SETTINGS`) and reads credentials from `s3`, `r2`, `gcs` and
`aws` secrets. `pintaildb-database` registers both file systems in every new database; `pintaildb-aws` and `pintaildb-azure`
send their requests through this crate's client. It depends only on `pintaildb-common`, whose `FileSystem`,
`FileHandle` and `FileOpener` traits it implements.

## How a read goes

```
URL ──► file system by scheme (HttpFileSystem / S3FileSystem)
          │  open: metadata cache hit, or HEAD (a ranged GET where HEAD is refused)
          │        → size, ETag, last-modified; S3: the request signed (SigV4 or GCS bearer token)
          ▼
        FileHandle::read_at(offset, len)
          │  one GET with Range: bytes=a-b, If-Match the ETag the open saw
          ▼
        client::request ──► idle connection to that host, or a new one (TCP / TLS / proxy)
                        ──► retry on connect errors and retryable statuses, with backoff
                        ──► follow redirects
```

The engine's threads are not async. A request is handed to a small tokio runtime the client owns, and the calling
thread waits for the answer, so a file system can be used from any thread.

## Design

**Reads are positional range requests.** A handle keeps what its open learned (size, ETag, last-modified) and
turns each `read_at` into one `Range` GET. It keeps no read buffer of its own: read-ahead and block caching are done
by the callers in `pintaildb-core` (the Parquet prefetcher and the external file cache), which know which ranges a scan
will want. Two cases fall back to whole files: a server that answers a range with `200` and the full body has that
body kept and served from memory afterwards, and `force_download` (or a file under `force_download_threshold`, or
one with no size) downloads the file in one GET, shared by the handles of one query.

**A file does not change under a query.** Every read sends the ETag its open saw (`If-Match` where the ETag is
strong) and checks the answer's, so a file replaced mid-query is an error rather than a mix of two versions
(`unsafe_disable_etag_checks` turns this off). S3 handles can also pin the object version (`s3_version_id_pinning`),
and GCS reads check the generation (`s3/version.rs`). What an open or a listing learns goes into the opener's
metadata cache, so the next open of the same path, or of a file a glob just listed, sends no HEAD.

**One client, shared connections, bounded retries.** `client.rs` keeps idle connections per origin and proxy and
reuses them (`http_keep_alive`). An idempotent request that fails to connect, or gets 408, 418, 429 or a 5xx other
than 501, 505 and 511 (or S3's `RequestTimeout` 400), is sent again up to `http_retries` times, after a
random wait of up to `http_retry_wait_ms × http_retry_backoff^attempt` (capped at 20 seconds). After a 429, a 503 or
S3's `SlowDown` it is sent up to five times more, and waits at least as long as `Retry-After` says (`retry.rs`). A query
that is stopped does not wait for either. POST is never retried. A GET or HEAD of which nothing comes for 5 seconds, and
a GET that gets less than a tenth of what others get from the server, is sent again on a new connection beside the
first, at most `http_retries` times. The one that is done or clearly ahead first is used, and only the bytes that did
not arrive are asked for again where the ETag and the range allow it (`stalled.rs`). Requests go through
`http_proxy` where one is set: plain HTTP in absolute form, HTTPS through `CONNECT`, with Basic authentication when
a user name is given. TLS uses the Mozilla roots or `ca_cert_file`. Each attempt can be written to the `HTTP` log
with secrets redacted (`log.rs`).

**S3 requests are signed per path.** `s3/auth.rs` picks the best secret for the path (or the `s3_*` settings, or
the `AWS_*` environment) and signs with AWS Signature Version 4, or a bearer token for GCS. `s3/endpoint.rs`
normalizes the endpoint once so routing and signing agree, and `s3/url.rs` builds virtual-hosted URLs
(`bucket.host/key`) by default, or path-style (`host/bucket/key`) with `s3_url_style = 'path'` or for a dotted bucket
over TLS. A 301 or 400 naming another region is sent once more to that region; a 401 or 403, or a 400 whose
error code says the token is stale (`ExpiredToken`, `InvalidToken`, `TokenRefreshRequired`), refreshes a secret that
can refresh (`httpfs_enable_credential_refresh`) and tries again.

**Writes are uploads.** An S3 file opened for writing (`s3/upload.rs`) fills a buffered part; the first full part
starts a multipart upload, and closing the file sends the last part and completes it, or sends the whole object in
one PUT if no part ever filled. Part sizes grow in tiers so that `s3_uploader_max_filesize` fits in
`s3_uploader_max_parts_per_file` parts. Several threads can write at once, each sending its own parts. A failed or
dropped upload is aborted, so no parts are left behind.

## Where to add things

| To add | Start in |
|---|---|
| a setting | `SETTINGS` in `src/lib.rs`, read in `HttpFileSystem::params` or `s3/auth.rs` |
| a client behaviour (header, timeout, TLS option) | `HttpParams` and `request_with_retries` in `src/client.rs` |
| an object store that speaks the S3 API | `SCHEMES` and `Provider` in `src/s3/auth.rs`, its URL rules in `src/s3/url.rs` |
| a test against a server | `src/test_server.rs` (feature `test-server`), which other crates' tests use too |

## Files

Every source file, with what it holds.

| File | What it does |
|---|---|
| `src/lib.rs` | `SETTINGS`, `DATABASE_SETTINGS` and `HttpFileSystem`: opens a URL with HEAD (or a ranged GET), uses the metadata and download caches, reads with range GETs and an ETag check (`HttpFile`, `ReadCheck`); `params` / `params_for` build `HttpParams` from settings and secrets |
| `src/grants.rs` | `GrantedFiles`: files read with URLs that a client of another process signed (`FileSystem::read_grants`), for workers, which have no credentials |
| `src/stalled.rs` | reads that get stuck: when they are sent again, and how two parts of an answer are joined |
| `src/client.rs` | the HTTP client: `HttpParams`, `Proxy`, `Method`, `Response`, `RequestError`, `request` / `request_with_body` over hyper and `tokio-rustls`, with connection reuse, redirects, retries and the proxy |
| `src/connect.rs` | `connect`: a TCP connection to a host by the first of its addresses that answers |
| `src/log.rs` | `Attempt`, `message`, `log_url`: the `HTTP` log entry of each request attempt, with headers and query strings redacted |
| `src/status.rs` | `status_message`: the name of each HTTP status code, for error messages |
| `src/url_credentials.rs` | Finds credentials in the URL of a web file (a user name, a pre-signed URL's signature), for a client that may not give any |
| `src/s3/glob.rs` | `S3GlobResult`: a glob's listings, flat or by directory several at once, and C++'s `Match` |
| `src/s3/mod.rs` | `S3FileSystem`: signed opens and range reads, globs over `ListObjectsV2`, region redirects, uploads, `remove_file` and bulk `remove_files`, credential refresh on 401/403 |
| `src/s3/auth.rs` | `Provider`, `SCHEMES`, `SECRET_TYPES`, `UrlStyle`, `AuthParams::resolve`: credentials and endpoint from secret, settings or environment; `create_headers` signs with SigV4 or a GCS bearer token |
| `src/s3/endpoint.rs` | `Endpoint::parse`: normalizes `s3_endpoint` / `ENDPOINT` values: a host name (with an optional port), a URL with a base path, or a bracketed IPv6 address |
| `src/s3/url.rs` | `ParsedUrl`: bucket, key and request URL in path or virtual-hosted style; `encode` / `decode` and URL query parameters |
| `src/s3/upload.rs` | `Upload`, `Config`, `Policy`: writes an object as one PUT or a multipart upload, chooses part sizes, aborts on failure |
| `src/s3/version.rs` | object versions: pins S3 `versionId` with `s3_version_id_pinning` and checks GCS generations on every read |
| `src/s3/xml.rs` | `parse_error`, `parse_listing`, `parse_upload_response`, `parse_delete_objects`; builds the `CompleteMultipartUpload` and `Delete` bodies |
| `src/test_server.rs` | `TestServer` and `TestProxy` (feature `test-server`): an in-memory HTTP and path-style S3 server that checks SigV4, over TCP or TLS (`TEST_CA_PEM`), and an HTTP proxy |
