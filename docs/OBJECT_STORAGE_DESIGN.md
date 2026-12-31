# Object storage: design (pintaildb-server phase 4, "Level 2")

Status: designed in phase 268; 4a done in phase 269, 4b in phase 273, 4c in phase 281, 4d in phase 291, 4e in phase 309, 4f in phase 312, 4g in phase 319; the MinIO acceptance run passed in phase 329 (§6); `read_text`/`read_blob` remote in phase 331; remote block prefetch in phase 334; S3 bulk delete and concurrent parts in phase 337; `storage_block_prefetch` in phase 345; the HTTP metadata cache in phase 346; S3's retryable answers in phase 355; the ETag check between reads in phase 356; `force_download` and `force_download_threshold` in phase 365; certificate verification in phase 370; `extra_http_headers` in phase 371; HTTP proxies in phase 391; SSE-C in phase 401; `s3_url_scheme_aliases` in phase 414; the glob's listing strategy in phase 435; refresh of `config` secrets in phase 444; a glob's region and warnings in phase 665; the query's download of a server that ignores ranges in phase 668; the lazy glob of `glob(...)` in phase 670, of `read_parquet` in phase 676, of `read_csv` and `read_json` in phase 679, and of a Parquet scan on several threads in phase 685, of CSV and JSON scans on several threads in phase 689, and of partitioned globs and `union_by_name` in phase 795; listing only the directories a partition filter allows in phase 806; the check of a query's whole downloads in phase 707; remote files in the external file cache in phase 710; no open of a file the cache holds and does not validate in phase 713; a server's freshness (`cache_valid_until`) in the external file cache in phase 716; a local disk cache of remote database blocks in phase 725, and of their logs in phase 749; its listing in phase 750, one limit for all processes in phase 760; the server's rotated keys in phase 770; its R2, GCS and Azure sections in phase 774; Azure proxies and request logs in phase 780, and its requests in EXPLAIN ANALYZE in phase 786, those over HTTP and to S3 in phase 787. `PINTAILDB_SERVER_DESIGN.md` §9 points here.

## 1. Goal

PintailDB reads and writes data on object storage the way the C++ baseline does with its `httpfs` extension:

- `read_parquet`, `read_csv`, `read_json`, `read_text`/`read_blob` and `glob` take `https://` and `s3://` paths
  (and `r2://`, `gcs://`/`gs://`, which C++ serves as S3 with other endpoints);
- `COPY ... TO 's3://...'` writes, by multipart upload;
- `ATTACH 's3://bucket/x.pintaildb' (READ_ONLY)` opens a database file on object storage, read-only;
- credentials come from `CREATE SECRET (TYPE s3, ...)` and the `s3_*` settings, as in C++.

And for the server: a `[[databases]]` entry may name a remote database file, opened read-only, so a server
can start on any machine and serve data it does not hold (the first step to "stateless compute").

Out of scope: writable database files on object storage (C++ does not do it either: a remote database is
read-only), Azure (C++ has it in a separate extension), `hf://`, distributed queries. (The `aws` extension's
`credential_chain` provider was first left out; it is done in phase 375, at the end of §6.)

## 2. What C++ does (the baseline)

- **`FileSystem` and `FileHandle`** (`common/file_system.hpp`): open with flags, positional `Read`/`Write`,
  `GetFileSize`, `GetLastModifiedTime`, `GetVersionTag` (the ETag, for the cache), `Glob`, `ListFiles`,
  `FileExists`, `RemoveFile`, `CreateDirectory`, `FileSync`, `Truncate`.
- **`VirtualFileSystem`** (`common/virtual_file_system.cpp`): the instance's file system. It holds sub-systems
  and gives each path to the first whose `CanHandleFile` takes it, else to the local one. Compressed files
  (`gzip`, `zstd`) are wrapped around whichever handle is opened.
- **`FileOpener`** (`common/file_opener.hpp`): what the file system is given at each open: the current
  settings (`TryGetCurrentSetting`), the client context, hence the secret manager, the HTTP utility and the
  logger. The file system knows nothing of the client; the opener brings the client's state down to it.
- **`httpfs`** (a separate repository, `duckdb/duckdb-httpfs`, autoloaded): `HTTPFileSystem` (HEAD for the
  size and ETag, range GETs, a per-query metadata cache) and `S3FileSystem` on top of it (SigV4 signing,
  `ListObjectsV2` for globs, multipart upload for writes, path or virtual-host URL style, endpoints for R2
  and GCS). Settings: `s3_region`, `s3_access_key_id`, `s3_secret_access_key`, `s3_session_token`,
  `s3_endpoint`, `s3_url_style`, `s3_use_ssl`, `s3_uploader_*`, `http_timeout`, `http_retries`,
  `http_keep_alive`, ... A secret whose scope is the longest prefix of the path wins over the settings.
- **The external file cache** (`storage/external_file_cache`) keeps blocks of remote files in memory, checked
  against the ETag.

## 3. What PintailDB has today

- File access is free functions in `pintaildb-core/src/execution/file_system.rs` (`read_range`, `read_file`,
  `glob`, `plain_file_size`, path expansion, `FileAccess`), and about 70 direct `std::fs` calls besides: the
  Parquet reader and its prefetch and page index, CSV, JSON, `COPY`, the block manager, the WAL, the log
  writer, temporary files, checksums and encryption.
- `pintaildb-capi/src/file_system.rs` (`pintaildb_file_system`) is the local file system only.
- The secret manager (`pintaildb-database/src/secret`) knows the `s3`, `r2` and `gcs` secret types by name, and
  answers that they need the `httpfs` extension.
- `pintaildb-database/src/settings.rs` knows the `s3_*` and `http_*` setting names as settings of an extension that
  is not loaded; `LOAD` and `INSTALL` succeed for the built-in `parquet`, `json`, `tpch` and `tpcds` only.
- `storage/external_file_cache.rs` is ported, with `is_remote` and the remote block sizes, so it is ready for
  remote reads.
- The workspace already has an HTTP client stack, in pintaildb-server: `hyper` 1 with `tokio-rustls` and the
  Mozilla roots (the JWKS fetch). `hmac` and `sha2` (for SigV4) are in `Cargo.lock`.

## 4. Design

### 4.1 The `FileSystem` trait, in `pintaildb-common`

A module `pintaildb-common/src/file_system/` with two traits, after C++'s, cut down to what the engine uses:

```rust
pub trait FileSystem: Send + Sync {
    fn name(&self) -> &str;
    fn can_handle(&self, path: &str) -> bool;
    fn open(&self, path: &str, flags: OpenFlags, opener: &dyn FileOpener) -> Result<Box<dyn FileHandle>>;
    fn glob(&self, pattern: &str, opener: &dyn FileOpener) -> Result<Vec<String>>;
    fn exists(&self, path: &str, opener: &dyn FileOpener) -> Result<bool>;
    fn remove(&self, path: &str, opener: &dyn FileOpener) -> Result<()>;
    fn create_directory(&self, path: &str, opener: &dyn FileOpener) -> Result<()>;
    // list, move, directory_exists: as call sites need them
}

pub trait FileHandle: Send + Sync {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<()>;
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()>;
    fn size(&self) -> Result<u64>;
    fn last_modified(&self) -> Result<Option<Timestamp>>;
    fn version_tag(&self) -> Result<String>; // the ETag, or "" for local files
    fn sync(&self) -> Result<()>;
    fn truncate(&self, len: u64) -> Result<()>;
    fn on_disk(&self) -> bool;
}
```

- Reads and writes are positional only: no seek position in the handle, so one handle can be read from many
  threads, as the Parquet reader's row groups and prefetch already do. C++'s sequential `Read` is for pipes
  and compressed streams, which keep their own position in a wrapper.
- `VirtualFileSystem` (also in `pintaildb-common`) holds the sub-systems and the local one, and picks one per
  path as C++ does. The database instance owns one; `SET disabled_filesystems` works on it.
- `LocalFileSystem` (in `pintaildb-common`, safe code, `std::fs` and `FileExt::read_at`/`write_at`) moves the
  local code of `execution/file_system.rs` there; its error messages stay those of C++'s local file system.
- `FileOpener` is a trait too: `setting(name) -> Option<Value>`, `secret(path, type) -> Option<SecretEntry-like
  data>`, `http_settings()`, `logger()`. The client context in `pintaildb-database` implements it. This keeps the
  crate order of `CLAUDE.md` §1: the file system sits low (`pintaildb-common`) and the client's state comes
  down through the trait. Nothing low imports the client.

### 4.2 Remote file systems, in a new crate `pintaildb-httpfs`

`crates/pintaildb-httpfs` depends on `pintaildb-common` only, and ports `httpfs`:

- `HttpFileSystem`: `https://`, `http://`. HEAD for size, ETag and last-modified (kept per query, as C++'s
  `http_metadata_cache`), range GETs, retries with backoff (`http_retries`, `http_retry_wait_ms`,
  `http_retry_backoff`), `http_timeout`. Read-only.
- `S3FileSystem`: `s3://`, `s3a://`, `s3n://`, `r2://`, `gcs://`, `gs://`. SigV4 signing (own code on `hmac` and
  `sha2`: a page of code, and it must sign exactly as C++ does for its tests' expected requests), path or
  virtual-host URL style, `s3_endpoint`, `s3_use_ssl`. `glob` lists with `ListObjectsV2` (XML) and matches with
  the engine's own `glob_match`, so `*`, `**` and `?` mean what they mean for local paths. Writes buffer
  `s3_uploader_max_part_size` parts and send them as a multipart upload; `sync` (end of `COPY`) completes it;
  a failed `COPY` aborts it.
- The HTTP client: `hyper` 1 and `tokio-rustls`, already used by the server. Engine threads are not async, so
  the crate holds a small tokio runtime of its own (two worker threads) and a pool of keep-alive connections,
  and a read blocks its engine thread on the request (`Runtime::block_on` from a non-runtime thread). This is
  the one place the engine waits on the network; the Parquet prefetch already reads ahead on its own threads.
- Not `object_store`: its credential chain, its listing and its retry and error behaviour are its own, not
  The C++ baseline's, and every setting and error message here has to match C++. Its crate is in the local registry, so
  it can be tried if porting `httpfs` turns out to be the slower road.

`pintaildb-database` registers the two file systems in each new instance's `VirtualFileSystem`, behind a cargo
feature `httpfs`, on by default. C++ autoloads `httpfs` on the first remote path; here it is built in, so
`LOAD httpfs` and `INSTALL httpfs` succeed, and `LOAD` adds its settings (phase 281), as for ICU. The secret
manager's `s3`, `r2` and `gcs` types (provider `config`) stop answering with the install hint.

### 4.3 The engine reads and writes through it

Every `std::fs` call outside `LocalFileSystem` becomes a call on the instance's `VirtualFileSystem`, in this order
(each its own phase, behaviour unchanged for local files, the corpus as the check):

1. `execution/file_system.rs`'s free functions take the file system and opener; `read_range`, `read_file`,
   `glob` call through them.
2. The readers: Parquet (through the external file cache, which then caches remote files as C++ does), CSV,
   JSON, `read_text`/`read_blob`, the binder's file checks.
3. Writes: `COPY TO` (CSV, Parquet, JSON), with `FILE_SIZE_BYTES` and partitioned writes making several files.
4. Database files: the block manager reads blocks with `read_at`. A remote file is opened read-only only;
   `ATTACH` of a remote path without `READ_ONLY` is C++'s error. The WAL, temporary files and the log writer
   stay local (C++ refuses them on remote paths).
5. `pintaildb-capi`'s `pintaildb_file_system` becomes the instance's `VirtualFileSystem`.

`unsafe` is not needed anywhere in this; the code in `storage/` that changes keeps its existing `unsafe` as is.

### 4.4 The server

- `[[databases]] path` may be remote. Such a database must have `read_only = true`; the server refuses to start
  otherwise, naming the entry.
- Credentials: a `[s3]` table in the server's configuration (`region`, `endpoint`, `url_style`, `use_ssl`), with
  the keys taken from the environment (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`) or a
  file of its own (0600, like the TLS key), never from the TOML itself. The server makes them a persistent
  secret of each instance at start, scoped to the bucket of each remote database.
- Credentials of users: none (decided 2026-12-20, done in phase 848). `CREATE SECRET`, `DROP SECRET`, the settings and
  URL parameters with credentials are refused on every path to the server, and the secrets and keys of the server's
  machine are neither used nor shown. So statements read remote files anonymously, where `enable_external_access` lets them
  read any. `Server::database` calls `Database::refuse_client_credentials` (`pintaildb-database/src/client_credentials.rs`)
  on each database it opens; the engine knows nothing of the server. The file systems learn of it from
  `FileOpener::takes_credentials`.
- Credentials of the configuration, for statements (decided 2026-12-20, done in phase 850): for the folders that
  `[[remote_files]]` lists (`paths`, `databases`), none by default. The right is a database's, not a user's: whoever may
  open the database could read there what another user of it loaded, and its caches are shared. `Server::database` gives
  each folder to `Database::grant_remote_files` (`pintaildb-database/src/remote_grants.rs`). `VirtualFileSystem` asks the
  statement's opener about every path (`FileOpener::granted`); a path under a granted folder is read with an opener
  that has the server's settings and keys, and of the client's settings only those that say how often and how much is
  asked. A client could otherwise send a bearer or session token to a server of its own (`s3_endpoint`, `http_proxy`,
  `ca_cert_file`) or show it in its log. Writes are refused there, and so are paths with `.` or `..`. With
  `enable_external_access` off, the folders are the database's `allowed_directories`.
- Remote reads in SQL: allowed, as `enable_external_access` decides; a
  `[limits] allow_remote_paths` (default true) turns remote reads off for a server that should only serve its
  own databases.
- Metrics: remote bytes read and written, requests and retries, per database
  (`pintaildb_remote_bytes_total{database, direction}`, `pintaildb_remote_requests_total{database, outcome}`).

## 5. Testing

- **Unit and integration tests need no network.** `pintaildb-httpfs` gets a fake S3 server for its tests: a hyper
  server on localhost that serves HEAD, range GET, `ListObjectsV2` and the multipart calls from a directory,
  and checks each request's SigV4 signature. SigV4 is also checked against the AWS documentation's published
  example signatures.
- **SQL tests:** the `httpfs` repository's `test/sql` files that use S3 run against the fake server (or MinIO,
  below) through the corpus runner. They are not in `../cpp-baseline`: `pintaildb-httpfs` is its own repository, so a
  copy of it at the commit `../cpp-baseline`'s extension config names is needed (a download: to be asked for).
- **Acceptance:** `tools/s3_acceptance/run.sh`, as `tools/oidc_acceptance/run.sh`: MinIO, a binary built from a
  release tag (MinIO publishes no images any more: its releases are source only; a local Docker image still works,
  `--pull never`), PintailDB and the C++ build with `httpfs` both reading the same
  bucket, and the server serving a remote read-only database. A run against real S3 is for someone with an
  account, by hand.
- **Speed:** TPC-H SF1 from Parquet in MinIO against C++ with `httpfs`, as the TPC-H timings are taken today.

## 6. Phases

| Phase | What | Done when |
|---|---|---|
| 4a | `FileSystem`, `FileHandle`, `FileOpener`, `VirtualFileSystem`, `LocalFileSystem` in `pintaildb-common`; the free functions of `execution/file_system.rs` go through them | the corpus and all tests pass unchanged |
| 4b | The readers (Parquet, CSV, JSON, text/blob) and the binder's file checks through the VFS | as 4a; no `std::fs` left in those files |
| 4c | `pintaildb-httpfs`: `HttpFileSystem`, the runtime and pool, `http_*` settings; `read_parquet('https://...')` | fake-server tests; C++'s results on the same files |
| 4d | `S3FileSystem` reads, SigV4, secrets `s3`/`r2`/`gcs` (`config`), `s3_*` settings, glob by listing | fake S3 (done, phase 291); MinIO and `httpfs`'s S3 read tests still to run |
| 4e | Writes: `COPY TO 's3://...'` by multipart upload, partitioned writes | as 4d, plus a failed `COPY` leaves no upload (fake S3 done, phase 309) |
| 4f | `ATTACH` of a remote database file, read-only; the C API's file system | a database written by C++ read from MinIO (fake S3 and HTTP, phase 312; MinIO, phase 329) |
| 4g | The server: remote `[[databases]]`, `[s3]`, metrics, `allow_remote_paths`; `tools/s3_acceptance` | the acceptance script passes (fake-S3 tests, phase 319; against MinIO, phase 329) |

**Done, 4a (phase 269):** `pintaildb-common/src/file_system/` has `FileSystem`, `FileHandle`, `OpenFlags`, `FileOpener`
(settings only so far, and `NoOpener`), `LocalFileSystem` and `VirtualFileSystem` (sub-systems by `can_handle`,
`set_disabled` with C++'s error). Each `DatabaseInstance` owns one, and the statement's thread is given it
(`execution::file_system::set_file_system`, next to `home_directory` and `file_search_path`); a thread that runs no
statement, such as a Parquet worker, gets a local-only one, which is the same while every file is local. Through it
go `read_range`, `read_file`, `plain_file_size`, `glob` and `is_pipe`; `glob_match` and `has_glob` moved to
`pintaildb-common`. Pipes and devices (`/dev/stdin`) are still read as streams, outside it. Left for 4b: the
remaining direct `std::fs` calls, the file system on worker threads (as `with_local_delay` is passed today), and
`disabled_filesystems` given to `set_disabled` (it is checked in a few places by hand today). One message changed:
"Cannot open file" names the path after `~` and `file:` are expanded, as C++'s does.

**Done, 4b (phase 273):** the readers open files through it: the Parquet scan (`ScanHandle`, its read heads and
direct reads), footers, bloom filters, page indexes and the metadata functions read a `FileReader`
(`execution/file_system.rs`: `Read` and `Seek` of its own position over a shared `FileHandle`, and the `parquet`
crate's `ChunkReader`); the sizes and times CSV, JSON and Parquet ask for come from `FileSystem::stats`
(`GetStatsIfExists`), which opens nothing, so a pipe is not opened to be measured. The pool's tasks
(`workers::carried`) and the Parquet scan's file-opening threads carry the statement's file system, as they carry its
time zone and file-system delay. `disabled_filesystems` is given to `set_disabled` at each statement, so a disabled
`LocalFileSystem` stops every reader with C++'s error (`crates/pintaildb/tests/file_systems.rs`). Left on `std::fs`,
for later steps: COPY's writes and its directory checks (4e), the database file, WAL and temporary files (4f, and
local-only), and the cache key of a Parquet footer (`canonicalize`, local paths only).

**Done, 4c (phase 281):** `crates/pintaildb-httpfs` (about 1.2k lines) reads `http://` and `https://` files, ported
from `pintaildb-httpfs` (cloned to `../cpp-baseline-httpfs` as the baseline). `client.rs` is the client of §4.2: a tokio
runtime of two workers, `hyper` 1 over `tokio-rustls` (Mozilla's roots, or `ca_cert_file` in their place), a pool of idle
keep-alive connections per origin, a timeout per attempt, redirects (up to 10), and C++'s retries
(`wait * backoff^tries`; 408, 418, 429 and 5xx other than 501, 505 and 511). `HttpFileSystem` sizes a file with
HEAD, and when the server refuses HEAD, with a GET of `bytes=0-1` (C++'s fallback); it reads with range GETs, and
keeps the whole body when a server answers a range with 200. Writes, and a `*` in a URL without
`allow_asterisks_in_http_paths`, give C++'s errors, as do a missing file (`HTTP HEAD error on '...' (HTTP 404 Not
Found)`) and a failing server (`status.rs` is C++'s table of status texts). The engine sends a remote path straight
to the file system's `glob` and skips the existence checks of local paths. Each statement's thread, the pool's
tasks and the Parquet opening threads carry the instance's file system and a `FileOpener` with the statement's
settings (`StatementFiles`), so `SET http_retries` and `disabled_filesystems = 'HTTPFileSystem'` reach every read.
The `http_*` settings and `force_download`, `auto_fallback_to_full_download`, `allow_asterisks_in_http_paths`,
`enable_server_cert_verification` and `ca_cert_file` are added by `LOAD httpfs` or by the first `SET`/`RESET` of
one of them, as C++ autoloads the extension there. `crates/pintaildb/tests/httpfs.rs` reads Parquet (a selective
query fetches under a third of the file), CSV and JSON from `pintaildb_httpfs::test_server`, and checks the errors,
the retries and the disabled file system. Left for later: no metadata cache, so a query sends several HEADs for a
file (C++'s `http_metadata_cache`) (done in phase 346), and no ETag check between reads (done in phase 356); `force_download` (done in phase
365) and `enable_server_cert_verification` exist but do nothing (certificates are always verified) (done in
phase 370); no extra headers
(`http_headers` secrets) (done in phase 371), proxy settings (done in phase 391) or HTTP logging (done in phase 392); `current_setting('http_timeout')` before any of the above
does not autoload. The C++ comparison on the same files waits for a C++ build with httpfs: the local build has
none and installs none.

**Done, 4d (phase 291):** `crates/pintaildb-httpfs/src/s3/` (about 1.9k lines with its tests) is `S3FileSystem`, for
`s3://`, `s3a://`, `s3n://`, `gcs://`, `gs://` and `r2://`, read-only. `auth.rs` resolves who a request is from and
where it goes as `S3AuthResolver` does: the best secret of type `s3`, `r2`, `gcs` or `aws` for the path, then the
`s3_*` settings, then the environment (`AWS_ACCESS_KEY_ID`, `AWS_REGION`, `PINTAILDB_S3_ENDPOINT`, ...); AWS's regional
endpoint unless one is given, GCS's `storage.googleapis.com` and path style, R2's required endpoint. It signs with
SigV4 (on `ring`, already in the build through rustls; checked against C++'s own test vector) or a GCS bearer token,
or not at all without keys. `endpoint.rs` and `url.rs` port `NormalizedS3Endpoint` and `S3Url::Parse` (path or
virtual-host style, a dotted bucket over TLS going path-style, C++'s URL encoding); `xml.rs` reads S3's `<Error>` and
`ListBucketResult`. An object opens with HEAD (404 is the error, other failures try a ranged GET as C++ does) and reads
with range GETs; a glob lists from the prefix before the first wildcard, page by page, and matches keys a segment at
a time with `**`; a 301 or 400 naming another region is sent once more there. Errors are C++'s: `HTTP GET error
reading 's3://...' (HTTP 403 Forbidden)` with S3's code and message and the provider's authentication or region hint.
`pintaildb-database` registers the file system, the `s3`, `r2`, `gcs` and `aws` secret types with their `config` provider
(`secret/s3_secrets.rs`; an R2 `ACCOUNT_ID` names its endpoint), and the `s3_*` settings, which start from the
environment as C++'s do and autoload httpfs on `SET`; `s3_url_style` is checked when set. The `FileOpener` gained
`secret`, which looks the path up in the connection's secret manager. `crates/pintaildb/tests/s3.rs` reads Parquet and
CSV from the test server's S3, which checks each request's signature by rebuilding it: credentials from a secret and
from settings, a secret scoped elsewhere, globs over paged listings, a corrected region, and the errors. Left for
later: writes (4e, done in phase 309); URL parameters (`s3_enable_deprecated_url_parameters`, off by default in C++ as well) (done in phase 399),
`s3_url_scheme_aliases` (done in phase 414), object versions, SSE-C (done in phase 401), credential refresh (done in phase 375 for `credential_chain` secrets), `extra_http_headers` and
proxies; C++'s per-directory listing strategy and `s3_list_concurrency` (a glob lists flat, one request at a time) (done in phase 435);
the sizes a listing gives are not kept, so each matched file is HEADed when opened (done in phase 346); the region a request learned is
not kept across opens (C++ does not keep it either: its request session is the handle's); S3's retryable error codes
in 4xx answers are not retried (5xx and 429 are, by the client) (done in phase 355).
Not yet run against MinIO or AWS (§7, question 3). `test/sql/secrets/secret_autoloading_errors.test` left
`known_passing.txt`: it expects `CREATE SECRET (TYPE S3)` to fail for want of httpfs, which is built in here, as in a
C++ build that links httpfs statically. `crates/pintaildb/tests/system_catalog_views.rs` fails on main before this phase
as well.

**Done, 4e (phase 309):** COPY writes through the file system. `execution/file_system.rs` gained `OutputFile`, a file
written from its start: a local `std::fs::File`, or a remote file system's handle written at the offset reached, which
`finish` completes (`FileSync`) and which, dropped unfinished, its file system abandons (`AbortFileWrite`). The CSV and
JSON writer (`PhysicalCopyToFile`) and the Parquet writer write to it and finish it when they close a file; an error
of the file system (an S3 status) is the statement's error as it is, not wrapped in "Could not write file". Partition
directories go through `create_directory_all` (nothing to make on S3), and the binder's `PrepareOutputDirectory` of a
remote path is C++'s: no file check, the files under it listed, removed with OVERWRITE, an error without it. In
`pintaildb-httpfs`, `s3/upload.rs` ports `S3UploadSession` and `S3UploadConfig`: writes must come in order; they fill a
part, a full part starts a multipart upload (`POST ?uploads`) and goes up (`PUT ?partNumber&uploadId`, its ETag
kept), and closing completes it (`POST ?uploadId` with C++'s XML) or, with no full part, PUTs the object whole. Part
sizes are C++'s: from 5 MiB, doubling over eleven tiers so that `s3_uploader_max_filesize` (80GB) fits in
`s3_uploader_max_parts_per_file` (10000), fixed from 8 MiB on R2; both settings are registered. A failure is the
upload's from then on, and when S3 knows its outcome the multipart upload is aborted (`DELETE ?uploadId`), C++'s
"Additionally, Failed to abort ..." added if that fails too; a POST that got no answer is left (C++'s ambiguous
outcome). Requests sign their body (`x-amz-content-sha256`), send `application/octet-stream`, and `s3_kms_key_id`'s
KMS headers on uploads; the client gained PUT, POST and DELETE with bodies, and does not retry a POST.
`remove_file` is a DELETE. `pintaildb_common::string_util::parse_formatted_bytes` moved down from `temporary.rs` for
the size setting. The test server's S3 takes PUT, the multipart calls and DELETE, checks each body's hash against
its signature and S3's 5 MiB minimum part, and `writes_s3_files_by_upload` checks a one-PUT file, a multipart one, a
partitioned write with and without OVERWRITE, a refused part and a failing query (no upload left, no object), and the
uploader's limits. Left: parts go up one at a time from the writing thread (C++ sends them concurrently); OVERWRITE
deletes one object at a time (not `POST ?delete`) (both done in phase 337); SSE-C (done in phase 401); not yet run against MinIO or AWS.

**Done, 4f (phase 312):** `ATTACH` of an `s3://` or `http(s)://` database file. A remote ATTACH with no mode given is
READ_ONLY, as C++'s `DatabaseManager::AttachDatabase` makes it; an explicit READ_WRITE gets httpfs's "Cannot open an
HTTP file for both reading and writing", and a missing file C++'s "Cannot open database ... in read-only mode:
database does not exist". `SingleFileBlockManager` reads through a `Source`, a local file or a file system's handle;
a remote file takes no file lock, is never written (its writer errors), and a block is one range read. The WAL of a
remote database is read whole through the file system. The C API's `pintaildb_file_system` is the database's
`VirtualFileSystem` with the opener of the context's connection (or, while a query runs on it, that of its
statement), so a handle opens what SQL opens, `disabled_filesystems` and secrets included; a handle keeps its own
position, and closing a remote file written completes it (`FileSync`, S3's upload). `crates/pintaildb/tests/s3.rs`
attaches C++'s `block_size_16kb.db` and a 500,000-row database from the fake S3 and over HTTP;
`crates/pintaildb-capi/tests/file_system.rs` covers local files and an S3 file written and read through the C API.
Left: no prefetch or cache of remote blocks (C++'s external file cache, §7 question 5), so each block read is a
request (prefetch done in phase 334; a local disk cache in phase 725); the WAL is read whole; not yet run against MinIO.

**Done, 4g (phase 319):** the server serves remote databases. `[[databases]]` (`name`, `path`, `read_only`) puts a
database at a path of its own, local or remote, in place of `<data_dir>/<name>.db`; a remote one without
`read_only = true` stops the server at start, naming the entry. `[s3]` (`region`, `endpoint`, `url_style`,
`use_ssl`, `credentials_file`) is how the server reaches S3: the keys come from the credentials file (a TOML of
`access_key_id`, `secret_access_key`, `session_token`), which is refused when its mode lets others read it, or from
`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN`. Unlike §4.4's plan, they do not become a
secret of the instance: the engine's new `Database::open_remote(path, read_only, settings)` (pintaildb-database's
`open_remote_file`) opens the file with a file system and opener of its own, outside any statement, and the file's
handle keeps those settings for the blocks it reads later, so no statement of a user ever sees the server's keys
(`Database::open` of a remote path is the same with none, which reads a public `https://` file). A remote
database's temporary files stay local (`.tmp`, or `<data_dir>/<name>.tmp` in the server), it takes no WAL, and the
server does not checkpoint it at shutdown. `[limits] allow_remote_paths = false` sets `disabled_filesystems` to the
HTTP and S3 file systems, which statements cannot turn back on; the server's own remote databases read on through
their open handles. Metrics: `VirtualFileSystem` gained `RemoteStats`, a database's counters, which openers hand to
httpfs (`HttpParams::stats`) and the request loop adds to as each request ends, so `/metrics` has
`pintaildb_remote_bytes_total{database, direction="read"|"written"}` and
`pintaildb_remote_requests_total{database, outcome="ok"|"error"|"retried"}` (an error is a status of 400 or more, or
no answer, after retries: the HEAD of an absent WAL counts as one). The C API's `pintaildb_file_system` and statements
count into the same database's counters. Tests: `crates/pintaildb/tests/s3.rs` opens a database from the fake S3 with
settings only (statements refused by S3 without their own), and over HTTP with `Database::open`;
`crates/pintaildb-server/tests/postgres_clients.rs` serves a remote database read-only over Postgres with the keys of
a credentials file, checks its metrics and shutdown, `allow_remote_paths = false`, and the start-up checks.
`tools/s3_acceptance/run.sh` runs the checks of §5 against MinIO (the image must be local; `--pull never`) and C++:
Parquet and a glob from `s3://`, ATTACH of C++'s file, a multipart COPY that C++ reads back, and the server serving
C++'s database with its metrics. Left: `[s3]` covers S3 only (no `[gcs]`/`[r2]` sections; their URLs work with `endpoint`); keys are read when a
database opens, so rotated session tokens need a restart (done in phase 770).

**Done, acceptance (phase 329):** `tools/s3_acceptance/run.sh` passes against MinIO built from source
(`RELEASE.2025-10-15T17-29-55Z`; the script runs the binary at `$MINIO`, or a local Docker image given as its
argument). C++ writes a 2,000,000-row database and Parquet files; PintailDB's shell reads the Parquet files from
`s3://` (one, and a glob) and ATTACHes C++'s database file with C++'s results on the local files; the attached file
takes no writes; a COPY TO `s3://` of more than 5 MiB goes up by multipart upload and C++ reads it back whole; and
pintaildb-server serves C++'s database from the bucket with the keys of a 0600 credentials file, over Postgres, with
C++'s results, an INSERT refused, and its remote bytes and requests in `/metrics`. Nothing in the engine or the
server needed a change: the fixes were the script's own (`-no-agent` for C++'s shell, which `AI_AGENT` puts in
agent mode; exact DECIMAL amounts, not DOUBLE sums whose last digits depend on the order; zsh's `path`, tied to
`$PATH`; a cleanup that `set -e` cut short). The check of C++ reading the bucket is skipped while C++'s httpfs is
not installed here.

**Done, phase 331:** `read_text` and `read_blob` (`bind_read_file` in `planner/binder/copy.rs`) read through the
file system: a file's content with `read_file`, its last-modified time with `file_stats` (for HTTP and S3, the
`Last-Modified` header), so `http(s)://` and `s3://` files and globs read as local ones do
(`read_text_and_read_blob_read_remote_files` in `crates/pintaildb/tests/s3.rs`).

**Done, remote block prefetch (phase 334):** a scan of a remote database reads runs of adjacent blocks in one range
request, as C++'s `StandardBufferManager::Prefetch` and `BatchRead` do for `RowGroup::RegisterScanIO`. Before a row
group's columns are read, `TableData::prefetch` collects the persistent blocks of the columns the scan needs and
`BufferManager::prefetch` drops those already in memory, sorts the rest into runs of adjacent ids of at most 32 MiB
(`MAX_PREFETCH_RUN_SIZE`), and reads each run of two or more blocks with `BlockManager::read_blocks`, one `read_at`
that is split and checked per block as `read_block` checks one; the blocks go into the pool as cached base-table
blocks. Like C++ it is best effort: it stops at the first run that fails, or that the memory limit refuses, and the
scan then reads those blocks one at a time. A local database is untouched. In `crates/pintaildb/tests/s3.rs` a
1,000,000-row database of 30 blocks scanned over HTTP takes 21 GETs, where it took 35 before, and a second scan
none. Left: the setting `storage_block_prefetch` exists but is not consulted (behaviour is always C++'s default,
`REMOTE_ONLY`) (done in phase 345); no local disk cache of remote blocks (§7 question 5) (done in phase 725).

**Done, phase 345:** `storage_block_prefetch` is consulted, as C++'s `SingleFileBlockManager::Prefetch` does it.
- The instance's `BufferPool` holds the mode (`StorageBlockPrefetch`). Each statement sets it from the setting, and
  loading a database file sets it from the instance's settings, so `SET` before `ATTACH` applies to the load.
- `BufferManager::prefetch_enabled` decides by the mode: never (`NEVER`), every file (`ALWAYS_PREFETCH`,
  `DEBUG_FORCE_ALWAYS`), or a remote file only (`REMOTE_ONLY`, the default). A row group's scan
  (`RegisterScanIO`) asks it before it prefetches.
- Loading a database prefetches its metadata blocks before the catalog is read
  (`SingleFileCheckpointReader::LoadFromStorage`), counted as metadata.
- The runs follow C++'s `RegisterPrefetch`: a lone block at the end of adjacent ids joins the run before it, when
  that run is within 32 MiB, rather than being read alone. `DEBUG_FORCE_ALWAYS` reads runs of one block as well.
- In `crates/pintaildb/tests/s3.rs`, the 30-block scan over HTTP takes 35 GETs with `NEVER`, 22 by default and 24
  with `DEBUG_FORCE_ALWAYS`. Attaching it takes 5 GETs either way, as its few metadata blocks are not adjacent. A
  local file prefetched with `ALWAYS_PREFETCH` gives the same result.

**Done, phase 337:** S3 bulk delete and concurrent upload parts, as C++'s httpfs does them.
- `FileSystem::remove_files` (`RemoveFiles`) removes one file at a time unless a file system does better. The
  `VirtualFileSystem` gives each file system its own files in one call. `S3FileSystem` groups the files by bucket and
  signing parameters and sends `POST ?delete` (`DeleteObjects`, quiet) for at most 1000 keys a request (700 for R2).
  The body carries its `Content-MD5`, which is signed. A `DeleteResult` that names keys gives C++'s "S3 bulk delete
  for ... failed" error, with the key, code and message of each.
- COPY with OVERWRITE into a remote directory now clears it with one `remove_files` call.
- `upload::Upload` (`S3UploadSession`) is shared state behind a lock and a condition variable. Writes from several
  threads, each at its own offset, wait for the writes before theirs, cut their parts under the lock and send them
  without it, so their parts go up at once. The first part starts the multipart upload and the others wait for it.
  After a failure the last operation to end aborts the upload, once, unless the failure was ambiguous.
- Tests in `crates/pintaildb/tests/s3.rs`: an OVERWRITE is one bulk delete, 1500 files are two (1000 and 500), a
  refused key gives C++'s error, and eight threads writing one file have parts in flight together and produce the
  writes in order.
- Left: none of PintailDB's own writers writes one file from several threads yet, so today the gain is for callers
  that do (the C API's file system); C++'s `RemoveFiles` also splits by credential-refresh identity, which we lack.

**Done, phase 346:** the HTTP metadata cache, as C++'s `HTTPMetadataCache`. Opening a remote file more than once no
longer sends a HEAD each time.
- `pintaildb_common::file_system::MetadataCache` keeps, by path, a file's size, ETag, last-modified time and freshness
  deadline. `FileOpener::metadata_cache` gives the cache to use (`TryGetMetadataCache`). It is the statement's own,
  which goes when the statement ends. With `enable_http_metadata_cache` it is the database's instead, kept across
  queries.
- HTTP and S3 opens, `stats` and `file_exists` look there before sending a HEAD, and put what the HEAD said there.
  A statement's cache keeps an answer only while it is fresh (`CanReuseCachedData`). The database's cache keeps it
  regardless (`OverridesResponseCachePolicy`).
- Freshness follows C++'s `ComputeCacheValidUntil` and `ApplyCachePolicy`: `s-maxage`, `max-age` or `Expires` less
  the age (`Age`, the request's time, `Date`). `no-cache`, `no-store`, `private` and `Vary: *` mean never fresh.
  An answer that says nothing of freshness is kept.
- Opening an S3 object for writing drops its entry.
- An S3 glob puts each listed object with its size, ETag and `LastModified` into the cache, so its files open with no
  HEAD. C++ hands the listing to the handle instead (`ExtendedOpenFileInfo`), and the handle caches it; the requests
  are the same.
- Tests:
  - Unit tests in `pintaildb-httpfs` cover the freshness rules and opens under each cache.
  - `the_metadata_cache_spares_head_requests` in `crates/pintaildb/tests/s3.rs` checks a glob and `read_text` of it
    with no HEAD, one HEAD a query for a file read twice, none across queries with the setting, and a write that
    drops the entry.
- Left: the ETag check between reads (`If-Match`, `unsafe_disable_etag_checks`) (done in phase 356), and object
  versions.

**Done, phase 355:** S3 answers that C++ retries are retried.
- `HTTPFSUtil::ShouldRetry`: the client retries a 400 whose error document has the code `RequestTimeout`, as it
  retries core's statuses. That covers the requests C++ marks `retry_timeout`: every idempotent one.
- `retry_received_response`: completing a multipart upload is sent again when S3 answers a 429, a 5xx, or an error
  document (even with a 200) with the code `InternalError`, `OperationAborted`, `SlowDown`, `ServiceUnavailable`,
  `TooManyRequests` or `RequestTimeout` (`IsRetryableReceivedResponse`). It is retried up to `http_retries` times,
  waiting as the client does. A completion with no answer is still not retried, as it is ambiguous.
- `retries_what_s3_says_to_retry` in `crates/pintaildb/tests/s3.rs` covers:
  - a read that times out three times;
  - a read that keeps timing out, with C++'s error;
  - a completion that fails twice and then succeeds;
  - a completion that keeps failing, with C++'s error and the upload aborted.

**Done, phase 787:** the `HTTPFS HTTP Stats` box of requests over HTTP and to S3, as `HTTPState` writes it.
- `HttpFileSystem::params_for` takes the connection's counters (`FileOpener::http_state`), and `request_with_retries`
  adds each attempt to them, redirects as part of it, as C++'s curl client does. A HEAD adds no bytes, unlike Azure's.
- No setting turns it on: a connection's analyzed plans have the box from its first HTTP or S3 request on, zeros included.
- Not in it: requests to Azure, though httpfs's client sends them, and those of the AWS credential chain.
- Test: `an_analyzed_plan_shows_the_requests_to_http_and_s3` (`crates/pintaildb/tests/s3.rs`), against what the server saw.

**Done, phase 786:** `azure_http_stats` shows a statement's Azure requests in its analyzed plan, as `AzureHTTPState` does.
- The counters (`HttpCounters`) are the connection's, reached through `FileOpener::azure_http_state` and set to 0 as each
  statement starts. `rest::send` adds to them: a request once, whatever its retries, and not those for tokens.
- As in C++: a HEAD adds its blob's `Content-Length` to the bytes received, a PATCH (ADLS Gen2) is not among the counts,
  and once a connection has counted, every later analyzed plan has the box.
- EXPLAIN ANALYZE here binds the statement twice, so requests that binding sends and no cache keeps count twice: they are
  sent twice. With the caches at their defaults the second binding finds the file's metadata.

**Done, phase 780:** Azure requests through an HTTP proxy, and in the HTTP log, as the azure extension has them.
- The proxy is the secret's `http_proxy`, else `HTTP_PROXY`; without a secret `azure_http_proxy`, which starts as
  `HTTP_PROXY`. It is read as curl reads it: credentials in the address, port 1080 where there is none. Only `http://`
  proxies are taken; an error names the proxy without its credentials.
- `HttpParams::log_redaction` replaces `redact_http_logs` for a request: the named URL parameters and headers are
  `REDACTED`, and header names are in lower case, as `HttpLoggingPolicy` writes them. An entry keeps the fields that
  other requests have (`duration_us`, `request_body_length`), and one without an answer says why, where C++ has NULL.
- Token requests take the proxy and are not logged, as in C++. A managed identity's go to the machine's own endpoint
  without the proxy; C++ gives them to it.
- Tests: `requests_go_through_the_proxy_of_the_settings_or_the_secret` and
  `requests_are_logged_without_what_the_azure_settings_hide` (`crates/pintaildb/tests/azure.rs`). The extension's own test
  files were not run: they need squid and Azurite.

**Done, phase 774:** the server's sections for the other stores: `[r2]`, `[gcs]` and `[azure]`.
- `RemoteAccess` (`pintaildb-database`) is what a remote database's file is read with: settings, a secret, and what gives the
  secret anew. `FixedOpener` hands the secret to its own file system alone. R2, Google Cloud Storage and Azure need a
  secret, as they take an endpoint, a bearer token or a provider from nothing else.
- `Config::remote_access` picks the section by the path's scheme. `r2://` and `gs://` without one go on with `[s3]`, as
  before. A section's secret has all the keys there are, empty ones too, so nothing comes from `AWS_*` variables.
- An Azure account's credential is replaced when Azure answers 401 or 403, or gives no token for it
  (`Account::send` in `pintaildb-azure`); C++ does not do this. The account's URL stays as it was.
- `allow_remote_paths = false` did not disable the two Azure file systems; it does now.
- A credentials file that is not valid TOML is reported by line, as the parser's message quotes it, keys and all. A
  client is told only to look in the server's log.
- Left: R2 and Google Cloud Storage keys have no source but the file; one section per store, so all its databases share
  an account. Real accounts have not been tried.
- Tests, in `postgres_clients.rs`: `r2_and_gcs_databases_are_read_with_the_keys_of_their_own_sections`,
  `azure_databases_are_read_with_the_credentials_of_their_section`,
  `a_client_is_not_told_what_is_wrong_with_the_credentials_file` and
  `the_sections_of_the_object_stores_are_checked_at_start`.

**Done, phase 770:** the server goes on with the keys that replace its own (`[s3]` `credentials_file`), without a restart.
- `FixedOpener` (`pintaildb-database`), which opens a server's remote database, has a `secret_refresher`, so the refresh of
  phase 375 works for it: a request refused with a 401, 403 or an expired token's 400 asks for the keys as they are
  now, and is sent once more if they changed. The file's handle keeps the new ones.
- The refreshed keys always have a session token, an empty one where there is none: what a secret lacks is taken from
  the settings the file was opened with, which would send the old key's token with the new key.
- The server (`refresh` in `config.rs`) reads the credentials file again, with the check of its mode. If that fails the
  client gets S3's refusal, and the reason goes to the log (`pintaildb_server::object_store` since phase 774), once for each change, as it names
  a file of the server.
- `Database::open_remote_with` (phase 774) is the same for Rust programs.
- A read-only open that the store refuses now fails with its error, as in C++; it said "database does not exist", which
  is only for a 404.
- Left: keys of the environment stay as they were at the start, and the server cannot get keys itself (an instance's
  or container's role, SSO), as a `credential_chain` secret does. Secrets in a worker's `--init` file are not read again.
- Tests: `an_open_remote_database_takes_new_keys_when_s3_refuses_its_own` (`crates/pintaildb/tests/s3.rs`) and
  `a_remote_database_is_read_on_with_the_keys_that_replace_its_own` (`postgres_clients.rs`).

**Done, phase 760:** the disk cache's limit holds for all processes that use its folder together. Before, each counted
the folder once and then only its own writes, so several could each fill the limit.
- The count is a file, `size`, in the cache's folder: the bytes, when the folder was last counted, and a checksum of
  both. A process locks it (`File::try_lock`), makes room if it has to, adds the block's bytes, unlocks it, and then
  writes the block.
- The count errs on the high side: a process that ends between counting and writing, or files deleted by hand, leave it
  too high. When it reaches the limit and is a minute old, the folder is counted anew before anything is deleted. Only
  blocks on their way to the disk during that can be missed, so the folder can pass the limit by those, and by the
  small `meta` files of files cached since.
- A process that cannot lock the count within 200 ms caches nothing for 10 seconds, and reads go on. A file system
  without locks shares the count without them, less exactly.
- A folder to delete is renamed first, so a write of another process to it fails instead of leaving part of a folder.
  That process takes the bytes off the count, and caches the file afresh at its next use, unless a newer version of the
  file took its place. Before, it did not cache the file again until it was opened again.
- `meta` is touched each minute a file is read, not only when it is opened, so a database that one process keeps
  reading does not look unused to the others. `last_used` of `pintaildb_remote_block_cache()` is that time.
- Processes with different limits each keep the whole folder under their own when they write, so the lowest one counts.
- Tests (`remote_block_cache.rs`): `caches_with_one_folder_share_its_limit`,
  `a_wrong_count_is_made_right_once_it_reaches_the_limit`, `a_count_another_process_keeps_locked_is_not_waited_for`, and
  `processes_share_the_limit`, where four processes write 32 MB under a limit of 1 MB.

**Done, phase 750:** `pintaildb_remote_block_cache()`, PintailDB's own table function, lists the disk cache.
- A row per version of a remote database file, not per block (a full cache has some 40,000): `path` (its URL), `etag`
  (NULL if it has none), `file_size`, `blocks` and `block_bytes` (those cached), `log_bytes`, `last_used` (the time
  eviction goes by) and `directory`.
- `RemoteBlockCache::files` reads the folder, so it also lists what other processes put there, and nothing needs to
  be attached. The binder gets the rows through the session (`RemoteBlockCacheRows`), with the settings of the
  statement's connection.
- The databases of a server share one folder. With `enable_external_access` off, only files the instance has attached
  are listed, so a client does not learn the URLs of other databases.
- Tests: `the_files_in_the_folder_are_listed` (`remote_block_cache.rs`) and
  `the_disk_cache_of_remote_databases_is_listed` (`crates/pintaildb/tests/s3.rs`).

**Done, phase 749:** the write-ahead log of a remote database is kept in the disk cache too, so an open reads it from
the network only when it changed. Each open still asks for its size and version (HEAD), as a log may appear, grow or
go while its database file stays the same.
- `read_log` (`storage/wal.rs`) reads a remote log through `read_log_cached` while the cache is on. The log is one
  file, `wal` or `wal.checkpoint`, in the folder of its database's blocks: the two are counted and deleted together,
  and a checkpoint, which changes the database file, leaves the old log behind with the old blocks. In a folder of
  its own, a small log would push out all the blocks of a database that fills the limit.
- The file holds the log's URL and version (ETag, modification time, size), the log, and a checksum of them. Replay
  takes a log that ends early for one a crash cut off, and drops its last rows without an error, so a damaged copy
  has to be told before: it is read from the file system again. For the same reason a log that the file system ends
  early is an error, and is not cached.
- A log or block larger than the whole limit is not kept, and deletes nothing to make room.
- Tests: `a_log_is_kept_with_its_database_and_checked` (`remote_block_cache.rs`) and
  `the_log_of_a_remote_database_is_cached_on_local_disk` (`crates/pintaildb/tests/s3.rs`).

**Done, phase 725:** a local disk cache of the blocks of remote database files (§7 question 5), so a database read
again, by the same process or a later one (a restarted server), reads its blocks from local disk. C++ has no such
cache; it is PintailDB's own.
- `storage/remote_block_cache.rs`: `RemoteBlockCache`, which the instance's `BufferPool` holds
  (`remote_block_cache()`), and `RemoteBlockFile`, the cached blocks of one version of one file. Blocks are files
  under `<remote_block_cache_directory>/pintaildb_remote_blocks/<hash of URL>-<hash of version>/`, each the block's
  bytes as the database file has them (checksum and any encryption on), written to a temporary file and renamed;
  `meta` holds the URL and version, to tell apart files whose names hash the same.
- The version is the handle's ETag, modification time, size and block size. A changed file gets a folder of its own,
  and the folders of its earlier versions are deleted, so a process still reading the old version never reads blocks
  of the new one (its cached reads only miss). A file whose file system gives neither ETag nor modification time is
  not cached.
- `SingleFileBlockManager::use_disk_cache` (from `load_database`) attaches the cache to a remote file;
  `read_block` and `read_blocks` of a remote file go through `read_remote_blocks`: a run all of whose blocks are
  cached is read from disk, otherwise with one read of the file, whose blocks are then cached. A cached block that
  does not verify is deleted and read from the file. The file's three headers are always read from the file.
- Settings, PintailDB's own (in `EXTENSION_SETTINGS`): `remote_block_cache_directory` (empty: off, the default;
  changing it needs `enable_external_access`) and `remote_block_cache_max_size` (a size, `10GB` by default; shown as
  `9.3 GiB`). Each statement passes them to the pool, as `storage_block_prefetch`; a remote file opened before any
  `SET` (`DatabaseInstance::open_remote_file`) takes them from its opener.
- Past the limit, the folders of the files used least recently (`meta`'s modification time, touched at each open)
  are deleted down to 90%, never the folder of the file being read; when that file alone fills the limit, its
  further blocks are not cached. The size is counted once per process and folder, then kept up by its own writes.
- The server: `[remote_block_cache]` (`directory`, `max_size`) caches the blocks of every remote `[[databases]]`
  entry, from the open of its file on.
- Tests: `remote_block_cache.rs`'s unit tests (versions, runs, a hash clash, the limit);
  `remote_database_blocks_are_cached_on_local_disk` (`crates/pintaildb/tests/s3.rs`: no GET for the blocks of a
  second instance, a damaged block read again, a changed file, off again, no validators, a small limit, the
  settings); `a_restarted_server_reads_a_remote_databases_blocks_from_its_disk_cache`
  (`crates/pintaildb-server/tests/postgres_clients.rs`).
- Left: the WAL of a remote database is still read whole from the file each open (done in phase 749); nothing lists
  the cache's contents (as `pintaildb_external_file_cache()` lists the memory cache) (done in phase 750); several
  processes count the folder's size each for itself, so together they can pass the limit until the next count
  (done in phase 760).

**Done, phase 716:** the external file cache follows what servers say of caching their answers (`Cache-Control`,
`Expires`), as C++'s `CacheValidationInfo::cache_valid_until` does.
- `FileHandle::cache_valid_until` (`GetCacheValidUntil`) gives the deadline of a handle's reads, in microseconds;
  `i64::MIN` where they may not be reused (`no-cache`, `no-store`, `private`, a `Vary` on `*` or on one of the
  request's `extra_http_headers`, or a lifetime already over). The HTTP and S3 handles keep it in `Freshness`
  (`pintaildb-httpfs/src/lib.rs`): it starts from the open's answer (`InitializeFromCacheEntry`) and each read's
  answer can make it earlier (`ApplyCachePolicy`). Phase 346's `response_valid_until` computes it, now with the
  request's params, for the `Vary` check and the override.
- `override_response_cache_policy` (`HttpParams`): a client that set `enable_external_file_cache` to true (`SET`,
  `FileOpener::user_setting`, C++'s `TryGetCurrentUserSetting`) or does not validate the cache gets no deadline at
  all, so servers' caching headers are ignored. The connection's opener reports the settings httpfs names in
  `USER_SETTINGS` that the client set, and `validate_external_file_cache` joins `DATABASE_SETTINGS`.
- `FileVersion` carries the deadline. `ExternalFileCache` follows C++:
  - `is_valid` (`IsValid`): never where either side prohibits reuse; always without validation; by the validators
    where either side has one; else while the size is the same and the cached deadline holds.
  - `open` (`GetFileHandle`): a validated cache, a first open, or an unvalidated entry whose deadline passed
    (`refresh_expired_cache`) checks the cached version. A check that passes without validators keeps the old
    deadline, so an open cannot renew it.
  - `can_use` (`CanUseCache`): without validation, while the deadline holds; with it, while the deadline holds, or,
    with no deadline, where the file has validators. Otherwise `read` reads the file and keeps nothing
    (`ReadUncached`), and `is_cached` says no.
  - `reconcile` (`ReconcileCacheAfterRead`): after a cached read, the handle's version now (its deadline perhaps
    made earlier by the read's answer) is checked against the cached one: the earlier deadline is kept, or the
    blocks go. `reconcile_after_read` (`execution/file_system.rs`) calls it for remote files from `CachingFile` and
    the Parquet reader's three cached reads.
  - `open_cached` (phase 713) declines an entry whose deadline passed, so the file is opened and checked.
- So a file without an ETag or `Last-Modified` is now cached while its server grants freshness, where before it was
  read again by every query; and an answer marked `no-store` or `private` is no longer kept.
- Differences: C++ keeps a block from a read whose answer prohibits reuse out of the cache as it is read
  (`share_block`); here it is kept and dropped right after by `reconcile`, which ends the same. A whole download a
  read falls back to (`ReadAtWithFallback`) does not tighten the handle's deadline here.
- Tests: unit tests in `storage/external_file_cache.rs` (`is_valid`, deadlines kept and tightened, prohibited
  answers, an expired unvalidated entry) and `pintaildb-httpfs` (`Vary` on an extra header, the override);
  `what_a_server_says_of_caching_decides_what_the_external_file_cache_keeps` (`s3.rs`): a file without validators
  fresh for an hour is read once, one with no deadline every time, `no-store` every time even with an ETag, `SET
  enable_external_file_cache = true` keeps it, and a `Vary` on an extra header reads it every time. The test server
  can leave out ETag and `Last-Modified` (`no_validators`).

**Done, phase 713:** a remote file that the external file cache holds and does not validate is not opened, as in
C++'s `CachingFileHandle` constructor: with `validate_external_file_cache = NO_VALIDATION` (or a local file with
`VALIDATE_REMOTE`) and blocks of the file in the cache, the reader neither sends a HEAD nor opens the file, and
opens it only when a read misses the cache (`GetFileHandle`).
- `ExternalFileCache::open_cached` gives the cached file and the size it was cached at, without a version, where
  the cache keeps the path, does not validate it and holds blocks of it; `ExternalFileCache::open` is unchanged for
  the rest.
- `CachingFile` (`execution/file_system.rs`, the CSV and JSON readers, `read_text` and `read_blob`) and the Parquet
  reader's `ScanHandle` (`parquet_prefetch.rs`) keep their file in a `OnceLock`, opened on the first read the cache
  misses. `ScanHandle` lost its `Deref` to the file for a `file()` that can fail; it logs `OPEN` and `CLOSE` only
  where the file was opened.
- What the readers asked of the file besides its bytes comes from the cache, as C++'s `GetFileSize` and
  `GetLastModifiedTime` do when not validating: `cached_file_stats` answers `file_size`, `try_plain_file_size` (the
  lazy CSV reader), Parquet's `file_version` (its footer and metadata caches) and `read_blob`'s `last_modified`.
- So a file that changed on the server is read as it was cached until its blocks leave the cache, as in C++.
- Left: C++ also lets a server's freshness (`cache_valid_until`, `IsExpired`) end an unvalidated entry; the handles
  here give none, so an entry lasts until it is evicted or the cache is turned off. Done in phase 716 (where a file
  system gives a deadline: httpfs gives none under `NO_VALIDATION`, as in C++).
- Tests: `a_cache_that_does_not_validate_reads_cached_files_without_opening_them` (`s3.rs`): with `NO_VALIDATION`,
  the second read of a remote Parquet, CSV, JSON and blob file sends neither a HEAD nor a GET, a file changed on the
  server is read as cached, and with `VALIDATE_REMOTE` the file is opened again (a HEAD) and re-read when its ETag
  changed, while the Parquet file's blocks still serve its bytes.

**Done, phase 710:** remote files are read through the instance's external file cache, as C++'s
`CachingFileSystemWrapper` with `CACHE_REMOTE_ONLY` and the Parquet reader's `CachingFileSystem` keep them.
- Before, the cache knew local files only (`file_version` reads the local metadata), so a remote file had no
  version and was never cached: each query read every byte from the server again.
- `FileVersion` is C++'s `CacheValidationInfo`: size, version tag and modification time. `FileReader::version` gives
  a remote file's from its open (`GetValidationInfo`): the ETag, or `gcs-generation:N`. Blocks are kept while
  `ExternalFileCache::IsValid` holds: a tag on either side decides; else equal modification times more than ten
  seconds ago. A file with neither is read again (C++ also takes a server's freshness, `cache_valid_until`; the
  handles here do not give it). Done in phase 716.
- The Parquet reader takes the version from its handle, so remote Parquet files are cached. The CSV and JSON
  readers, `read_text` and `read_blob` read through `read_file_cached` and `read_range_cached`
  (`execution/file_system.rs`, `CachingFile`), as C++'s CSV file handle, JSON reader and direct file reader open
  files with `CACHE_REMOTE_ONLY`. A database's blocks, its WAL and the other readers (Avro, Iceberg, Excel,
  extensions) are not cached, as in C++.
- Left: C++ opens no handle at all for a file whose blocks are cached when validation is off
  (`validate_external_file_cache = NO_VALIDATION`); here the open still asks the server (or the metadata cache).
  Done in phase 713.
- Tests: `remote_files_are_read_through_the_external_file_cache` (`s3.rs`): the second read of a remote Parquet,
  CSV, JSON and blob file sends no GET, the files are listed by `pintaildb_external_file_cache()`, a file of a new
  ETag is read again, and `enable_external_file_cache = false` reads the server. Tests that count requests to a
  file the test server changes without a new ETag turn the cache off.

**Done, phase 707:** a handle reads a whole download another handle of the query made only if it is the version
the handle opened, as C++'s `HTTPFileSystem::ValidateCachedFile`.
- `CachedCheck` (`pintaildb-httpfs/src/lib.rs`) holds what a handle's reads ask of a download: the ETag of its read
  check (none with `unsafe_disable_etag_checks`, or where a GCS generation replaces it), and the GCS generation it
  reads (`VersionRead::cached_generation`). The URL's chosen generation passes a download that names none
  (`object_version`); one the open saw does not (`GCS_GENERATION_MATCH`).
- `WholeFile::get` checks a download of the query before a handle first reads it (`TryGetCachedFileHandle` in
  `ReadAt`), and `WholeFile::fall_back` checks the download it gets (`FullDownload`). A mismatch is C++'s error
  (`Cached contents of file "..." do not match the version captured when it was opened`), and the database's
  metadata cache forgets the file.
- A download at open (`force_download`, `force_download_threshold`) is checked only for the generation, as C++
  clears the ETag there; an S3 open passes that check to `open_file_info`.
- The full GET of a handle that falls back after a range request sends its `If-Match` and checks the answer's ETag
  (`RunGetRequest`), where it only compared sizes.
- Tests: `a_download_of_another_version_is_not_read_by_a_handle_that_opened_this_one` (HTTP, in `lib.rs`) and
  `a_download_of_another_generation_is_not_read_by_a_handle_that_opened_this_one` (GCS, in `s3/mod.rs`). The fallback
  GET's check is tested since phase 721: `the_full_get_a_read_falls_back_to_asks_for_the_version_the_handle_opened`
  (`lib.rs`) answers ranges with a short 206 that has no ETag and ignores `If-Match` (the test server's
  `short_ranges`, as a proxy that mangles ranges), so the read falls back. The full GET sends `If-Match` for the
  ETag the handle opened; a file changed since is the server's 412, and a server that ignores `If-Match` sends the
  new ETag, both C++'s errors.

**Done, phase 356:** reads check that a remote file is still the one they opened, as C++'s `HTTPReadConfig` does.
- An HTTP or S3 handle keeps the ETag its open saw (from the HEAD, the metadata cache or a listing).
- Each range read sends it as `If-Match` (`ApplyReadCondition`), where it is a strong ETag (`IsStrongETag`).
- A 412 is C++'s "changed after it was opened" error (`ThrowIfReadConditionFailed`).
- A successful answer with another ETag (quotes aside) is C++'s "was initially ... and now it returned ..." error
  (`ValidateResponseVersion`). That catches a server that ignores `If-Match`, or a weak ETag.
- Either error drops the file from the database's metadata cache (`EraseGlobalCacheEntry`), so the next query opens
  the new version.
- `unsafe_disable_etag_checks` (a setting of the extension, added to its list) turns the checks off.
- Tests:
  - `reads_check_the_etag_the_open_saw` in `pintaildb-httpfs` covers both errors, a new open, and the setting.
  - `a_file_that_changed_since_it_was_opened_is_an_error` in `crates/pintaildb/tests/s3.rs` changes an object under
    a stale cache entry and checks the error, the recovery, and the setting.
- Left: object versions (`s3_version_id_pinning`, GCS generations) (done in phase 398); a full download's cached
  copy is not checked against the ETag (`ValidateCachedFile`), as it is the handle's own (done in phase 707).

**Done, phase 365:** whole-file downloads, as C++'s `FullDownload`.
- `force_download`: an HTTP or S3 open sends no HEAD. It downloads the whole file with one GET and reads from memory
  after (`TryInitializeRead`). Size, ETag and last-modified time come from that GET. The metadata cache is neither
  read nor filled. A missing file is the GET's error (`HTTP GET error on '...' (HTTP 404 Not Found)`).
- `stats` gets a file's size the way an open does, as C++ opens a handle for it. So a statement's size check and its
  opens share one GET. There a missing file is no file (`ReturnNullIfNotExists`), not an error.
- `force_download_threshold` (UBIGINT, default 0, added to the extension's settings): after the HEAD, a file smaller
  than it is downloaded whole. So is a file whose HEAD gives no size. This is `InitializeFileInfo`: C++ always has a
  query state there, so a size of 0 always downloads.
- Reads of a download made after a HEAD have no ETag check: the download is the version the handle reads. C++ clears the
  condition there, since servers can give HEAD and GET different ETags.
- The handles of one statement share a file's download. `pintaildb_common::file_system::DownloadCache` is C++'s
  `HTTPState` file states, and `FileOpener::download_cache` gives the statement's. A handle that opens a file while
  another downloads it waits for that download (`StartCachedFileDownload`). A failed download leaves nothing behind.
  The next statement downloads again (`HTTPState::QueryEnd`).
- Tests:
  - `download_cache.rs` covers one download for many handles, threads included, and a retry after a failure.
  - `a_file_without_a_size_or_with_force_download_is_read_whole` in `pintaildb-httpfs` covers both settings and a file
    of no size.
  - `force_download_gets_a_file_whole_with_one_request` in `crates/pintaildb/tests/s3.rs` reads a Parquet file twice in
    a query over HTTP and over S3. It checks for no HEAD, one GET of exactly the file's bytes, a new GET for the next
    query, the 404, and the threshold on either side of the file's size.
- Left: a read answered with 200 instead of a range keeps the file for its own handle only; C++ puts it in the
  query's downloads (`force_full_download`) (done in phase 668).

**Done, phase 370:** server certificate checks, as C++'s curl client makes them.
- `enable_curl_server_cert_verification` (BOOLEAN, default true, added to the extension's settings) turns the check
  off. A connection then takes any certificate: `CURLOPT_SSL_VERIFYPEER` and `VERIFYHOST` 0. rustls still checks
  the handshake's signatures against the certificate sent.
- `enable_server_cert_verification` stays as it was: in C++ it is the httplib client's setting, and this client
  stands in for curl, the default.
- A secret's `verify_ssl` overrides the setting (`ReadSecrets`, `override_verify_ssl`). For `http(s)://` URLs this
  is the best `http` secret for the URL; for S3 URLs, the best `s3`/`r2`/`gcs`/`aws` secret.
- `ca_cert_file` is now the whole set of trusted certificates, in place of the Mozilla roots, as C++ uses it in
  place of the system's bundle. A file with none trusts nothing. `SET ca_cert_file = NULL` is C++'s error, and a
  path is made absolute when it is set (`SetCACertFile`).
- Idle connections are kept by origin and, over TLS, by trust (verification and `ca_cert_file`). A connection made
  with verification off is not used for a request that checks (`HTTPFSConnectionConfig::Matches`).
- `TestServer::start_tls` serves over TLS, with a certificate issued by a test CA (`TEST_CA_PEM`).
- Tests:
  - `server_certificates_are_checked_unless_verification_is_off` in `pintaildb-httpfs` covers the default roots,
    `ca_cert_file` with the CA and with a file of none, the pool, and either setting.
  - `https_checks_certificates_as_the_settings_and_secrets_say` and `an_s3_secret_s_verify_ssl_reaches_its_requests`
    in `crates/pintaildb/tests/httpfs.rs` cover the same through SQL: `SET ca_cert_file` (NULL, a relative path, the
    CA), the setting, and an `http` and an S3 secret's `verify_ssl` either way.
- Left: C++ reads `ca_cert_file` through the database's file system, so `allowed_paths` applies to it; here the
  client reads it directly. C++ with no `ca_cert_file` uses the first system bundle it finds (`/etc/ssl/...`); here
  it is the Mozilla roots compiled in. `enable_curl_server_cert_verification` is not marked deprecated in
  `pintaildb_settings()`, as it is in C++.

**Done, phase 371:** `extra_http_headers`, as C++'s `MergeExtraHeaders` and `CreateConfiguredS3Headers`.
- The setting `extra_http_headers` (MAP(VARCHAR, VARCHAR), empty by default) is the database's unless a scope is
  given (`SetScope::GLOBAL`). `SET` refuses NULL, and a NULL value for a header (`SetExtraHTTPHeaders`).
- The best secret for a URL merges its own `EXTRA_HTTP_HEADERS` over the setting's, a header at a time by name as
  given. That is an `http` secret for `http(s)://`, and an `s3`/`r2`/`gcs`/`aws` secret for S3. A NULL value there
  fails the request with the same error.
- HTTP: every request sends them, over its own headers whatever their case (`CreateRequest`). A HEAD and a GET of a
  whole file leave out a configured `Range` (`RunHeadRequest`, `RunGetRequest`).
- S3: a configured header HTTPFS sets itself is an error (`HTTPFSOwnedS3Headers`): `Host`, `Authorization`, `Range`,
  `If-Match`, the `x-amz-*` it signs, and for GCS `x-goog-user-project` and `x-goog-if-generation-match`. So are two
  that differ only by case. The error comes before any request is sent.
- S3 signs a configured header where it signs such a header (`x-amz-*`, `x-goog-*`, `content-type`,
  `content-md5`), with its runs of blanks made one space in the canonical request (`NormalizeHeaderValue`). The test
  server now checks signatures that way too, and records each request's headers.
- Tests:
  - `extra_headers_go_over_a_request_s_own` in `pintaildb-httpfs` covers the merge, the override and `Range`.
  - `configured_headers_are_checked_sent_and_signed` in `s3/auth.rs` covers the checks and the signed headers.
  - `extra_http_headers_go_with_every_request` and `extra_http_headers_on_s3_are_signed_and_may_not_take_httpfs_s_own`
    in `crates/pintaildb/tests/httpfs.rs` cover SQL: the default `{}`, the database scope, a secret's override,
    `map_concat`, the NULL errors, a signed S3 header, both S3 errors, and no request sent for them.
- Left: C++ also sends its `User-Agent` (`SetUserAgent`); this client sends its own.

**Done, phase 375:** the C++ aws extension, built in as `crates/pintaildb-aws` behind the default `aws` feature
of `pintaildb-database`.
- Why not `aws-config`: it locks 189 crates, among them `aws-lc-sys` (C and CMake) and the generated STS, SSO and
  SSO-OIDC SDKs. `pintaildb-aws` instead reuses the `pintaildb-httpfs` HTTP client and signs its STS calls with its own
  SigV4 (checked against the AWS documentation's example).
- `pintaildb-aws` resolves credentials and the region. The providers are the environment, the config and credentials
  files, `credential_process`, SSO (from the token cache), STS assume-role, web identity, ECS container
  credentials and instance metadata (IMDSv2). The default chain and the `CHAIN` values follow C++.
- `secret/aws_secrets.rs` in `pintaildb-database` builds the secret, as `s3_secrets.rs` does for `config`:
  `credential_chain` for `s3`, `r2`, `gcs`, `aws` and `rds`, and `none`. It also holds the `aws_default` storage
  with its lazy `__aws_default` and `__aws_default_s3` secrets, added on `LOAD aws`, and writes the region
  warning to the log.
- Refresh: `FileOpener::secret_refresher` gives the S3 requester a closure. On a 401 or 403 the requester rebuilds
  the secret from its `refresh_info` once and retries, unless `httpfs_enable_credential_refresh` is off.
  `load_aws_credentials()` gives C++'s "no longer supported" error.
- Tests:
  - `crates/pintaildb-aws/tests/chain.rs` covers each provider against fake files, a fixed environment and a local
    mock of the metadata, container, STS and SSO endpoints;
  - `crates/pintaildb/tests/aws.rs` covers the secret strings, the errors, the default secrets and a refresh.
- The extension's own SQL tests, run through the runner with a fake HOME and the C++ system function names changed to
  `pintaildb_*` (22 files):
  - 5 pass: `aws_credential_chain_external_access`, `aws_default_secret_external_access`,
    `aws_default_secret_persistent_none`, `aws_network_via_duckdb_setting`, and `aws_secret_region_warning`
    (with the credential files of `scripts/create_minio_credential_file.sh` under the fake HOME).
  - 2 pass once a few statements are cut:
    - `aws_default_secret` reads `pintaildb_secrets(redact=false)`, which our runner refuses: unlike the C++
      runner, it does not open databases with `allow_unredacted_secrets`;
    - in `aws_errors`, the statements that expect `credential_chain` and `s3` to be missing before `LOAD`
      fail, because both are built in.
  - 2 fail on what is not ported: `aws_default_secret_identity` (RDS and Redshift attach) and
    `cloudformation_functions`.
  - 13 need a MinIO or S3 test server, real AWS credentials or an RDS server, so the runner skips them.
- Differences from C++:
  - RDS tokens are not generated (an `rds` secret is made, then using it is not implemented). The Redshift, RDS
    and ARN storages, the `cloudformation_*` functions, `quack_on_ec2` and the session id are not ported.
  - `aws_network_calls_via_duckdb` exists but changes nothing: all calls already go through our own client.
  - Each STS session lasts 900 seconds, while an `sts` chain's `expiration` is now + 300 s, as in C++.
  - AssumeRole from a profile:
    - its expiry is STS's real one, where C++ gives a placeholder;
    - its source credentials come from `source_profile`, where C++ uses the default chain;
    - its session name is `pintaildb-<ms>`.
  - SSO tokens are read from the cache and not refreshed through SSO-OIDC.
  - The `config` provider still refuses `REFRESH`.
  - The `aws_default` storage is listed after the other storages.

**Done, phase 376:** Azure Blob Storage and ADLS Gen2, ported from the C++ baseline's azure extension into the
crate `pintaildb-azure` (a default feature `azure` of `pintaildb-database`, as httpfs and excel are).
- File systems: `AzureBlobStorageFileSystem` (`az://`, `azure://`) and `AzureDfsStorageFileSystem` (`abfss://`,
  `abfs://`). They read in concurrent range GETs, glob over paged listings a path segment at a time (`**` only at
  the end for abfss, as in C++), and write: block blobs by Put Block and Put Block List (committed every
  `azure_write_staged_blocks_per_commit` blocks), DFS files by append and flush. They answer `file_exists`,
  `directory_exists`, stats and `remove_file`, and fill the metadata cache from listings.
- The Blob and DFS REST calls, Shared Key signing, SAS tokens and Entra ID bearer tokens are written in the crate,
  on `pintaildb-httpfs`'s HTTP client (no Azure SDK). Tokens: a service principal's secret or certificate (RS256
  JWT), workload identity, managed identity (IMDS and App Service), the Azure CLI, the environment, and
  `DefaultAzureCredential`'s chain; cached and refreshed five minutes before they expire.
- `CREATE SECRET (TYPE azure)` with the providers `config` (connection string or account name),
  `credential_chain`, `managed_identity`, `service_principal` and `access_token`; their parameters, redaction
  and `secret_string` match C++'s. The 18 `azure_*` settings, with C++'s defaults.
- Shared hooks changed: `pintaildb-httpfs`'s client has `PATCH` and a response's reason phrase; `SecretValues`
  carries the secret's provider.
- Core, to match C++: a remote path that is no file and has no glob is read as a directory (`FALLBACK_GLOB`, as
  local paths already were); `glob()` and `read_text`/`read_blob` raise a remote file system's errors instead of
  finding nothing; a quoted table name with a remote scheme asks that file system whether the file exists, so
  `FROM 'az://x'` gives the URL error.
- Tests:
  - `crates/pintaildb/tests/azure.rs` against `pintaildb_azure::test_server`, a mock account that checks every Shared
    Key signature and bearer token: reads, globs over paged listings, secrets and their output, block writes,
    ADLS Gen2, tokens of a service principal and a managed identity, and C++'s errors.
  - `tools/azurite/run.sh <azure extension checkout>` runs the extension's sqllogictest files against Azurite
    (3.35.0, on 127.0.0.1:28000). `azure_secret`, `azure_glob`, `azure_writes` and `azure_scope_and_full_path`
    pass; `azure`, `azure_etag`, `azure_vfs_ops` and `http` fail on one statement each, for the reasons below.
  - The same queries in the pintaildb shell and in the C++ baseline's 2.0.1 CLI with the azure extension, against
    Azurite, give the same output.
- What differs from C++, and why:
  - No HTTP proxy: an `azure_http_proxy` setting or a secret's `http_proxy` is a "not supported yet" error.
    `pintaildb-httpfs`'s client has no proxy support to reuse. The `test/sql/proxy` files need squid besides. (Done in
    phase 780.)
  - No `Azure HTTP Stats` in EXPLAIN ANALYZE (done in phase 786), and no HTTP logging (done in phase 780): pintail's profiler and log have no
    hook for a file system's requests yet (`azure.test:51`, `azure_etag.test`, `http.test`, `fs_logs.test`,
    `http_log_redaction.test`).
  - `INSTALL 'az://…'` (`azure_vfs_ops.test`) is not ported: PintailDB has its own extension system (Phase 14).
  - `azure_read_buffer_size` reads are not buffered across reads of a handle, and `azure_context_caching` keeps
    no client between queries: the settings are accepted and do nothing. The metadata cache still spares HEADs.
  - A bearer token may be sent over plain http to a loopback host (for tests); C++'s SDK refuses http always.
  - abfss reads and HEADs go to the DFS endpoint; the C++ SDK sends them to the blob endpoint. Same answers.
  - Azurite has no DFS endpoint, so abfss is tested against the mock only; `test/sql/cloud` needs a real account
    and was not run.
  - The C++ extension compared against is the one 2.0.1 installs (bf93a0af8f), not the commit
    `cpp-baseline/.github/config/extensions/azure.cmake` pins.

**Done, phase 391:** HTTP proxies, as C++'s curl client uses them.
- The database's `http_proxy`, `http_proxy_username` and `http_proxy_password` reach the file systems
  (`HTTPParams::Initialize`). `http_proxy` starts as the `HTTP_PROXY` environment variable
  (`HTTPProxySetting::ResetGlobal`).
- The best secret for a URL overrides them (`ReadSecrets`): an `http` secret for `http(s)://`, an S3 one for S3. A
  non-empty `HTTP_PROXY` replaces the proxy; `HTTP_PROXY_USERNAME` and `HTTP_PROXY_PASSWORD` replace the
  credentials where the secret has them.
- `[http://]host[:port]` is parsed as `ParseHTTPProxyHost` parses it, port 80 by default, with C++'s two errors.
- Plain HTTP requests go to the proxy in absolute form. HTTPS goes through a `CONNECT` tunnel, with TLS inside it.
  With a user name, requests (or the `CONNECT`) carry `Proxy-Authorization: Basic`. A tunnel the proxy refuses is
  `CONNECT tunnel failed, response N`.
- Idle connections are kept apart by proxy and credentials, as `HTTPTransportConfig` compares them.
- `TestProxy` in the test server is such a proxy: it passes requests on, opens tunnels, can require credentials
  (407), and keeps each connection's first request. The test server takes absolute-form targets.
- Tests:
  - `proxies_parse_as_cpp_parses_them` in `client.rs` covers the parsing, its errors and the Basic credentials.
  - `requests_go_through_the_http_proxy` in `crates/pintaildb/tests/httpfs.rs` covers SQL: plain HTTP in absolute
    form, a 407 then the settings' credentials, HTTPS through `CONNECT`, a secret's proxy and credentials, none
    after it is dropped, and the parse error.
  - `s3_requests_go_through_a_secret_s_proxy` covers an S3 secret's proxy.
- Left: no HTTPS proxy (`https://` in `http_proxy`), as C++ has none either; no `NO_PROXY`.

**Done, phase 392:** HTTP logging (`HTTPUtil::LogRequest`).
- With `CALL enable_logging('HTTP')`, every attempt of a request is logged as an `HTTP` entry at `DEBUG`, in the
  message `HTTPLogType::ConstructLogMessage` writes, so `pintaildb_logs_parsed('HTTP')` reads it.
  - The request part has its type, URL, headers (the client's `User-Agent` first), start time, duration in ms and µs,
    and body length (NULL for none).
  - The response part has the status by its enum name (`OK_200`, or the number for one without a name), the reason
    and the headers. A request that got no answer has the status `INVALID` and the error as its reason.
- `redact_http_logs` (on by default) redacts as C++ does:
  - header values outside C++'s allow lists of request and response headers;
  - the URL's user info, and its query string or fragment.
  - `x-amz-server-side-encryption-customer-key` is redacted even when it is off, as `HTTPFSUtil::LogRequest` does.
- How it reaches the client: `pintaildb-httpfs` cannot name the log manager, so `FileOpener::http_logger` gives it a
  `pintaildb_common::file_system::HttpLogger`. `pintaildb_core::logging::HttpLog` implements it with the connection's
  `LogTarget`, and `HttpParams.logger` carries it.
- Tests:
  - `crates/pintaildb-httpfs/src/log.rs` covers the URL redaction, the status names and the header redaction.
  - `requests_are_logged_with_their_headers_redacted` in `crates/pintaildb/tests/httpfs.rs` covers SQL: timings, a
    HEAD and the statuses, the redacted and plain values of a header, the URL, and `INVALID` once per attempt.
- Left: a redirect is one attempt, logged with the URL first asked for, as curl follows it inside one request.

**Done, phase 393:** a remote CSV file is asked for once when its query is bound.
- The binder sizes a file to decide whether to sniff it a buffer at a time (`streamed_size`). For a remote file that
  was an `is_file` (an open) and then the open of the read, so a missing or unreachable file was asked for twice,
  each time with all its retries. C++ opens it once.
- `try_plain_file_size` now opens a remote file once for its size and returns the open's error, which is the error
  the read would fail with. Local files are unchanged, and the scan's own callers keep `streamed_size`.
- `a_csv_file_is_asked_for_once` in `crates/pintaildb/tests/httpfs.rs` counts one HEAD for a missing file and one
  for a file that is there. The HTTP logging test now expects exactly three attempts with `http_retries = 2`, as
  C++'s `http_log_timing.test` does.

**Done, phase 398:** object versions, as C++'s `HTTPObjectVersion` keeps them (`crates/pintaildb-httpfs/src/s3/version.rs`).
- The metadata cache keeps the version a store served (`CachedMetadata.object_version`), so the database's cache
  carries it across queries.
- S3 answers with `x-amz-version-id`. With `s3_version_id_pinning` (a new setting, off by default), a handle keeps
  the version its open saw, or the cache had, and its reads and downloads ask for it with `versionId`, signed.
  Those reads send no `If-Match`, and still check the ETag they get.
- GCS answers with `x-goog-generation` (a positive decimal; two that differ are an error). It is kept always, and
  reads check it in place of the ETag (`GCS generation on reading file ... was initially N and now it returned M`),
  which drops the database cache's entry.
  - With a bearer token, reads also send `x-goog-if-generation-match`, and a 412 is C++'s `Object version ...
    changed after it was opened` error.
  - HMAC-signed requests don't send it, as GCS refuses it on them.
- A GCS handle's version tag (for the caches of file contents) is `gcs-generation:N`.
- The test server keeps every version of a file: answers carry `x-amz-version-id: vN` and `x-goog-generation: N`,
  a read can ask for `versionId=vN`, and `x-goog-if-generation-match` is checked.
- Tests:
  - `version.rs` covers parsing, the provider rules and the version tag.
  - `s3_version_id_pinning_reads_the_version_a_file_was_opened_at` and `gcs_reads_check_the_generation_they_opened`
    in `crates/pintaildb/tests/s3.rs` cover SQL.
- Left: choosing a version in the URL (`?s3_version_id=`, `?gcs_generation=`), which is one of C++'s URL parameters
  (`s3_enable_deprecated_url_parameters`), not taken here (done in phase 399). A cached copy of a whole file is not
  checked against the version (`ValidateCachedFile`) (done in phase 707).

**Done, phase 399:** S3 URL parameters, C++'s deprecated behaviour, off by default as there.
- `s3_enable_deprecated_url_parameters` (BOOLEAN, NULL by default, set for the database) turns them on. Once set
  to false it stays false: SET to anything else, or RESET, is refused, as `S3URLParametersOption::Set` refuses it.
- With it on, and `s3_url_compatibility_mode` off, what follows a URL's `?` is not part of the key
  (`S3Url::ReadQueryParams`, `ParseQueryParameters`):
  - `s3_region`, `s3_access_key_id`, `s3_secret_access_key`, `s3_session_token`, `s3_endpoint`, `s3_url_style`,
    `s3_use_ssl` and `s3_requester_pays` override the secret and the settings; for GCS so does `gcs_user_project`.
  - `s3_version_id`, or `gcs_generation` for GCS, chooses the version that the HEAD and every GET ask for
    (`versionId`, `generation`). A chosen GCS generation is checked in place of the ETag. Writing to a version, or
    globbing with one, is refused with C++'s errors.
  - Unknown, duplicate and malformed parameters get C++'s errors.
  - `s3_sse_c_key` is recognised but refused, as SSE-C is not ported (taken since phase 401).
- A glob matches what precedes the query, and passes the query on to the files it finds.
- Errors show the URL without its parameters. While they are off, an error of a URL with a `?` adds C++'s hint
  (`LegacyURLBehaviorHint`).
- Tests:
  - `auth.rs` and `url.rs` cover parsing, overrides and errors.
  - `url_parameters_override_secrets_and_choose_versions` in `crates/pintaildb/tests/s3.rs` covers SQL: the hint,
    a URL's key over a wrong secret, a chosen version, globs, the write and glob refusals, and the lock.
- Left: SSE-C (`s3_sse_c_key`) (done in phase 401); `endpoint_from_url` does not exempt the request from
  `allowed_paths` checks, as remote paths are not checked against them here.

**Done, phase 401:** SSE-C, server-side encryption with a customer's key (`S3SSECustomerKey`).
- An S3 secret takes `SSE_C_KEY`: canonical base64 of 256 bits, checked when the secret is made (C++'s error, which
  does not repeat the key) and redacted in `pintaildb_secrets()`. AWS, R2 and GCS secrets do not take it, and there is
  no setting, as in C++.
- With URL parameters on, `?s3_sse_c_key=` overrides the secret's key, and an empty one clears it. A `+` decoded to a
  space is put back; a malformed key gets C++'s error with the hint to percent-encode.
- Before any request, C++'s checks in its order: not with `KMS_KEY_ID`, the S3 profile only (not GCS or R2, by
  scheme or endpoint), an HTTPS endpoint, and both `KEY_ID` and `SECRET`.
- `x-amz-server-side-encryption-customer-algorithm` (`AES256`), `-key` and `-key-md5` are sent and signed with the
  requests of an object's contents (`uses_sse_customer_headers`): HEAD, GET, PUT, and a multipart upload's start,
  parts and completion. A listing, a delete, a bulk delete and an abort send none.
- The key header is redacted in the HTTP log even with `redact_http_logs = false` (phase 392), and parameters print
  without it (`Debug`).
- Tests:
  - `sse_c_keys_are_checked_and_sent_with_object_requests` in `auth.rs` covers C++'s test keys and digests, the bad
    keys, the URL parameter, the checks and the signed headers.
  - `sse_c_keys_go_with_object_requests_only` in `crates/pintaildb/tests/s3.rs` covers SQL over TLS: the secret's
    display and refusals, reads, a PUT, a multipart upload, a glob and an overwrite with the key on exactly the
    object requests, the log, the checks with no request sent, and the URL's key over none, over a secret's, and
    cleared.
- Left: credential refresh, which would rebuild these headers with a refreshed key, is not ported for the S3 secrets
  that take a key (`REFRESH` is refused; phase 375 refreshes `credential_chain` secrets, which take none, and a URL's
  key is read again with the refreshed secret) (done in phase 444); a secret's key is not tried against a real S3 or
  MinIO.

**Done, phase 414:** `s3_url_scheme_aliases`, schemes served as plain S3 (`S3UrlScheme`'s aliases).
- The setting is a `VARCHAR[]` of the database, `[]` by default. A SET is checked as C++'s `NormalizeAliases` does:
  each scheme lower case, trimmed and once; not NULL; a bare scheme (`oss`, not `oss://`); and not one another file
  system serves (S3's own, C++'s `EXTENSION_FILE_PREFIXES`, `file` and `abfs`). `SET SESSION` and `RESET SESSION`
  are refused ("can only be set globally"). Extension options' `on_set` now get the scope, and RESET calls it, as
  C++'s `set_function`.
- `FileSystem::apply_settings` gives a file system the settings a statement starts with, before it routes a path;
  `S3FileSystem` keeps the prefixes of the aliases (`GetAliasPrefixes`, which filters a value that is not normalised)
  and takes those paths in `can_handle`, as C++'s `CanHandleFile` reads `DBConfig`. Built-in schemes and local paths
  are decided without the lock. Each database has its own.
- An aliased URL is S3 (`MatchRoutedUrl`): its secret is the one scoped to it (an S3 secret's default scope has no
  alias), it never takes AWS's automatic endpoint, and no endpoint is C++'s error, which a URL parameter cannot clear.
  Globs keep the alias in what they find.
- The errors of a missing R2 endpoint, an alias's endpoint and GCS Requester Pays now end with the URL-parameter hint,
  as in C++.
- Tests:
  - `scheme_aliases_are_checked_matched_and_need_an_endpoint` in `auth.rs` covers normalising, the refusals, the
    filter, matching and the endpoint rule.
  - `url_scheme_aliases_are_served_as_s3` in `crates/pintaildb/tests/s3.rs` covers SQL: no routing before the setting,
    reads, a glob and a write signed with the alias's secret, the default scope, `which_secret`, every refusal, the
    scope, another connection and another database, the endpoint errors, and RESET and `[]`.
- Left: an S3 secret for an alias needs `SCOPE`, as in C++; scopes compare case-sensitively, so `OSS://` routes but
  does not find a secret scoped `oss://` (as in C++). `SET LOCAL` is refused for every setting here.

**Done, phase 435:** the glob's listing strategy (`S3GlobResult` of `s3_list.cpp`), in `s3/glob.rs`.
- A glob starts with a flat listing under the part before its first wildcard. If that page has a next one and its
  keys are dense in their directories (`ContainsDenseDirectories`: under a hundredth as many directories as keys, or
  few enough that the listings at once pay), it is listed again by directory (`delimiter=/`). Then only the
  directories the pattern may match are listed (`Match` in prefix mode), and a page's objects and directories are
  merged by key, so what it finds stays in key order.
- Directories are listed several at once, on threads of their own: a window of at most `async_threads + 1` and
  `s3_list_concurrency` (256, at least 1). It halves when S3 throttled any listing of a wave (429 or 503, counted by
  the HTTP client's retries) and grows by one when it did not. A directory that ran out of retries while throttled
  is listed once more, alone, before its error is the glob's.
- `s3_allow_recursive_globbing = false` keeps a glob flat. `async_threads` reaches the file systems' opener.
- Matching is C++'s: segments split without empty ones, and `**` matches no segment only before another (`a/**`
  no longer matches the file `a`).
- Tests:
  - `keys_match_as_cpp_matches_them` in `glob.rs` covers both modes of `Match`.
  - `globs_list_by_directory_when_directories_are_dense` in `crates/pintaildb/tests/s3.rs` covers SQL against the test
    server, which now answers `delimiter=/` with common prefixes: the listing by directory, a directory the pattern
    cannot match left alone, listings at once, the same files flat with `s3_list_concurrency = 4` and with
    `s3_allow_recursive_globbing = false`, the setting's refusals, and a throttled directory listed once more, or
    failing the glob.
- Left: C++'s warning when S3 throttles the window down, and its region warning of a glob (no log of the context
  here, only the HTTP log); C++ gives the files a glob found the region S3 redirected it to (`s3_region`), which
  opening each one learns again here (all three done in phase 665); C++ expands a glob lazily, a page at a time, where
  this lists it whole (done for `glob(...)` in phase 670, `read_parquet` in phase 676, `read_csv` and `read_json` in phase 679).

**Done, phase 689:** CSV and JSON scans on several threads read files while their glob is still listed, and a CSV
scan of several files runs on threads, as C++'s `CSVGlobalState` hands threads the files' buffers.
- A CSV scan of more than one file that keeps no rejects reads a file per morsel (`csv::parallel_files`,
  `csv::scan_file`), local files too: a fixed count when the files are all found, open-ended while a remote glob is
  listed. Each morsel reads its file as the single-thread scan does (a `CsvScanState` limited to that file), so the
  rows, file names, row numbers and sniffing of later files are the same. An error goes through `first_error`, which
  scans the files in order for the first one, as before. One file is still cut into parts among threads.
- A JSON scan of files still listed is open-ended (`ParallelJsonScan::open_ended`): a thread that needs a part not
  yet found reads the next file and cuts it into parts (`add_file_parts`), compressed files too. A list found whole
  keeps the parts of every file, read first, as before (only while they total 8 MB to 4 GB).
- Tests: `csv_files_on_threads.rs`: 40 files at 4 threads give the rows, names, row numbers, groups and union of one
  thread, on more than one thread, and the error of the first bad file of two. In `s3.rs`,
  `a_scan_on_threads_reads_files_while_the_glob_is_listed` checks CSV and JSON too, and an empty later pattern.

**Done, phase 685:** a Parquet scan on several threads reads files while its glob is still listed, as C++'s
`MultiFileGlobalState` hands threads the next file as they come to it.
- The executor's parallel sources can be open-ended (`PhysicalOperator::open_ended`): threads claim morsels in
  turn, and `parallel_morsel` says whether each one is there; the first one that isn't ends the scan.
  `run_parallel` (`execution/mod.rs`) then needs no count up front. Every other source still gives its count.
- `PhysicalParquetScan::parallel_source` is open-ended while its `FileList` still lists a remote glob
  (`FileList::listing`). With read-ahead, the jobs come from the `Cursor::Files` the single-thread scan uses, and
  the morsel is the job's batch index. Without it, `Morsels::Found` makes the row groups of the next files morsels
  as threads ask for them, reading each footer then. A list found whole (local files, or a glob listed already)
  keeps the morsels of every file, as before.
- An open-ended scan has no `morsel_unit`, so the distributed planner doesn't split it.
- Tests: `a_parquet_scan_on_threads_reads_files_while_the_glob_is_listed` in `crates/pintaildb/tests/s3.rs`: 1200
  files of two row groups, 100 to a page, at 4 threads, with read-ahead and without. Every page is listed and every
  row read, and the 201st file is read before the last page is listed (before, it was read only after).
- Left: the CSV and JSON scans on several threads still need every file (CSV splits only one file among threads;
  JSON reads its files whole first; done in phase 689).

**Done, phase 844:** Azure's globs are found as they are asked for, and a filter on hive partitions leaves directories out
of them, as phases 676 and 806 did for S3. **Not in C++**, which lists everything when the glob is opened.
- One glob for both services, `crates/pintaildb-azure/src/glob.rs`, over a trait for their two listings (`Lister`).
- `abfss://` walks the directories, one after another, and doesn't go into one that is ruled out.
- `az://`, and what is under a final `**` of `abfss://`, lists every name in pages. Azure has no `start-after` that
  every account and Azurite take, and its markers are its own. So when a page ends in a directory that is ruled out, the
  directories beside it and beside those it is in are listed by themselves (`delimiter=/`), and each one wanted is then
  listed alone (`Glob::beside`). When the last page had names of `n` directories, the `d` left take about `d / n` pages;
  the wanted ones take at least one request each. Where that is more, the glob goes on page by page, for good. Once
  directories of a level were listed to the end, their mean size tells what leaving one out saves; where that is less
  than it costs, that level is listed whole from then on. It can still take a few requests more than the whole listing
  (33 for 30 in the test, for one month of every year), and more where directories are of very different sizes.
- An account with a hierarchical namespace may sort `a/x` before `a-b`, others the other way round. Where the directories'
  names leave open which were listed, or a directory's names don't come after it, the glob goes on page by page.
- A glob opened for a scan now gives the files in the order Azure lists them in, page by page. C++ sorts them all;
  `glob()` still does.
- Tests: `a_partition_filter_lists_only_the_directories_it_allows` in `crates/pintaildb/tests/azure.rs`, and those in
  `glob.rs`, which compare every page size and both orders with the whole listing.
- Left: listings are one at a time; types detected from the values take every file, as for S3.

**Done, phase 806:** a filter on hive partitions leaves directories out of an S3 glob's listing. **Not in C++**, which
lists every file and then leaves some out (`HivePartitioning::ApplyFiltersToFileList`).
- It works where the glob is still being listed when the optimizer has the filters: where phase 795 settled the
  partitions' types early (`hive_types`, `hive_types_autocast = false`, or asked-for partitions found to be VARCHAR).
  Types detected from the values still need every file at bind.
- `prune_files` (`optimizer/scan_filters.rs`) gives the `FileList` the filters that read only hive partitions
  (`DirectoryFilters`). They are worked out for a directory's path as for a file's: a filter that reads a partition not
  yet in the path, or that can't be worked out (a value that can't be cast), says nothing. The files found are then
  filtered as before, so the files read are the same.
- `FileList::pruned` is a list of its own that goes on from where the bind stopped, as other scans of the query may share
  the bind's list. `GlobFiles::pruned` gives it a copy of the S3 glob, with the directories already listed or still
  to list, less those ruled out.
- By directory, the glob doesn't go into a directory that is ruled out. Flat, when a page ends in one, the next page
  starts after it (`start-after`), so it takes never more pages than the whole listing. A server that begins again
  instead doesn't know `start-after`: that page is dropped, and the glob goes on page by page.
- Not known of directories left out: their number of files (`EXPLAIN`'s `Scanning Files` shows only those read), files
  with other partitions than the first's, and whether a later pattern finds any file (no error then).
- A filter that reads no hive partition and no file name no longer lists every file.
- Test: `a_partition_filter_lists_only_the_directories_it_allows` in `crates/pintaildb/tests/s3.rs`.
- Left: Azure's globs, which list everything when they are opened (done in phase 844); types detected from the values; a filter on the file
  name; skipping several flat directories in a row with one request (each takes a page).

**Done, phase 795:** partitioned globs stop listing where the files after can't change what the bind finds, and
`union_by_name` reads the files' schemas in parallel while the glob is listed.
- `hive_partition_columns` (`planner/binder/copy.rs`) takes the `FileList` and goes through it file by file:
  - Detected (no `hive_partitioning` or `hive_types`): every file is listed, as one later file could mean that there are
    no partitions, or make a type VARCHAR. It stops at the first file that differs, as C++ does
    (`AutoDetectHivePartitioningInternal`); it listed the rest before.
  - Asked for (`hive_partitioning = true` or `hive_types`): it stops once every partition's type is settled, which is
    when it is given, `hive_types_autocast` is false, or a value made it VARCHAR.
- The files found after that are checked as they are found (`FileList::expect_partitions`). **Differs from C++**, which
  lists every file at bind: a file with other partitions is the error of the scan that comes to it, and a `LIMIT` that is
  done before that gives its rows. Only a remote glob still being listed is treated so; local files fail the bind.
- `union_by_name` of Parquet and CSV (`FileList::read_after_first`): the query's threads read the schemas, as
  `UnionByName::ReadUnionData` does with a task for each file; PintailDB read them one after another. One thread lists the
  next page when the files found run out, while the others go on reading, where C++ lists everything first. The schema,
  the order of its columns and the error (the listing's, else that of the first file that failed) don't depend on the
  threads.
- Tests, in `crates/pintaildb/tests/s3.rs`: `a_partitioned_glob_lists_no_further_than_its_types_need` and
  `union_by_name_reads_the_schemas_while_the_glob_is_listed`.
- Left: a filter on a partition still lists every file to leave some out, as in C++ (done in phase 806).

**Done, phase 679:** `read_csv` and `read_json` find their files as they are asked for, as `read_parquet` does
since phase 676.
- `CsvScanData.files` is a `CsvFiles` (`execution/csv.rs`): the `FileList`, with the first file's layout (dialect,
  header, rows skipped, columns), which every file takes and the scan sniffs again as it opens it (`CSVFileScan`), or
  with `union_by_name` the layout of each file, which it sniffs at bind and so lists them all. `JsonScanData.files` is
  the `FileList` itself.
- The bind sniffs the first file, and more of them only up to `files_to_sniff` (10) for CSV and
  `maximum_sample_files` (32) for JSON, each fetched as it is needed (`GetFile`). Hive partitions are detected as
  `read_parquet` detects them. `read_json` decides `geojson` from the first file's name, as `JSONScan::Bind` does,
  where it looked at every file. The `schema` option, `sniff_csv`'s check of one file and a CSV scan that stores its
  rejects (whose files are numbered on across scans) list every file.
- The estimate of a CSV scan is each file's size when 500 files or fewer are found, otherwise the first file's
  estimate for each of twice that (`MultiFileCardinality`); that of a JSON scan counts its files the same way.
- A CSV scan of one file still splits it among threads; a JSON scan on several threads still reads every file
  first. A pattern that finds nothing is the bind's error while the first file is looked for, the scan's after.
- Tests: `read_csv_and_read_json_list_and_open_only_the_files_a_query_needs` in `crates/pintaildb/tests/s3.rs`:
  1200 files of each, 100 a page; `count(*)` lists 12 pages and reads every file, `LIMIT 3` lists one page and opens
  at most the files the bind samples; a hive-partitioned CSV glob lists every page, and `union_by_name` every page and
  file.

**Done, phase 676:** `read_parquet` finds its files as they are asked for, as C++'s `MultiFileReader` reads a
`GlobMultiFileList`.
- `ParquetScanData.files` is a `FileList` (`execution/multi_file.rs`), shared by the bind, the plan and the scan: its
  patterns in turn, a remote glob listed a page at a time (`FileSystem::glob_files`), anything else found at once.
  `get(i)` lists as far as file `i` (`GetFile`), `count(n)` until `n` are found (`GetFileCount`), `found(i)` only
  what was found (`FETCH_IF_AVAILABLE`), and `all()` the rest (`GetAllFiles`).
- The bind reads the schema of the first file only. Hive partitions are detected from the first file's path, and
  every file is listed only when that path has partitions or partitioning is asked for
  (`AutoDetectHivePartitioningInternal`); `union_by_name` lists them all, for their schemas. A pattern that finds
  nothing is the bind's error while the first file is looked for, the scan's after.
- The cardinality estimate counts up to 500 files, twice that when there are more (`GetFileCount(500)`); the
  statistics, which are only of files the bind opened, count up to `maximum_files_for_stats`.
- A scan on one thread (a `LIMIT`) takes the next file as it comes to it, and opens ahead only the files found
  already. A scan on several threads lists every file, as it hands out the row groups of every file at once.
- Filters on hive partitions or the file name list every file to leave some out (`ComplexFilterPushdown`), but only
  when a filter reads such a column; `column_statistics` of files too. EXPLAIN (SQL) and plan serialization name every
  file.
- Tests: `read_parquet_lists_and_opens_only_the_files_a_query_needs` in `crates/pintaildb/tests/s3.rs`: 1200 files of
  100 a page; `count(*)` lists 12 pages and reads every file, `LIMIT 3` lists one page and opens no more than it found;
  a hive-partitioned glob and `union_by_name` list every page; a pattern that finds nothing fails the bind, or the
  scan when it is not the first.
- Left: `read_csv` and `read_json` still list a glob whole at bind (done in phase 679); a scan on several threads
  still lists every file before its first row (the executor gives morsels out by a count known at the start; done
  in phase 685).

**Done, phase 670:** `glob(...)` finds its files as it runs, a page of S3's listing at a time, as C++'s
`GlobMultiFileList` (a `LazyMultiFileList`) does.
- `FileSystem::glob_files` gives a `GlobFiles` whose `next_files` is `ExpandNextPath`: S3's glob lists one more page
  (under the shared path, or of the last directory) and gives the objects it puts first that match; every other file
  system gives all of `glob` at once. `glob` is still the whole list, for the callers that need it.
- `glob(...)` binds to a scan (`execution/glob_scan.rs`) that opens each pattern's glob when it reaches it. As
  `GlobFunction`, the first file of a chunk is fetched however many pages that takes and the rest only from what was
  found, so `SELECT * FROM glob('s3://…') LIMIT 3` lists one page, and a later pattern is not listed at all while an
  earlier one gives enough. EXPLAIN lists nothing. A failed listing is the query's error when the scan reaches it,
  where it was the bind's.
- EXPLAIN shows the scan as C++ does, a box named after the function with `Function: GLOB` and `~1 row` (no cardinality
  function); a table function a client registered is named after its function too, where it was `Table Scan`.
- Left: `read_parquet`, `read_csv`, `read_json` and the other readers still list a glob whole when they bind. C++'s
  `MultiFileReader` binds on the first file and takes the rest as the scan asks; here the scan's file list, statistics,
  cardinality and file pruning all take the files as a list known at bind.
- Tests: `a_glob_lists_only_the_pages_a_query_needs` in `crates/pintaildb/tests/s3.rs`: 500 keys, 100 a page; the
  whole glob lists five pages, `LIMIT 3` one, `LIMIT 2 OFFSET 150` two, a pattern whose first match is on the last
  page five, two patterns with `LIMIT 1` one, and EXPLAIN none.

**Done, phase 668:** a server that ignores ranges is downloaded once for the query, as C++'s `ReadAtWithFallback`
does.
- A range read whose answer has another length than asked for (`Content-Length`, else what came) means the server
  does not do ranges (`ValidateContentLength`). With `auto_fallback_to_full_download` (on by default) the handle
  warns (`Falling back to full file download for file '…': the server does not support HTTP range requests.
  Performance and memory usage are potentially degraded.`) and puts the whole file in the query's downloads
  (`FullDownload` into `HTTPState`). A 200 is the whole file, so it is kept as it came; C++ sends a second GET there.
  Another answer (a 206 of the wrong length) is downloaded with a GET.
- A whole file of another size than the handle's HEAD said is C++'s error (`The size reported by HEAD for '…' was N
  bytes, but the full GET downloaded M bytes. …`), and the download is dropped.
- Without the fallback it is C++'s `RangeRequestNotSupportedException` (`Content-Length from server mismatches
  requested range, …`). S3 handles never fall back (`auto_fallback_to_full_file_download = false` in
  `S3FileHandle`), so an S3 server that ignores ranges is that error; before, the object was kept as for HTTP.
- Each read asks the query's downloads first (`TryGetCachedFileHandle`), so the other handles of the file read the
  copy, and an open that finds the file there sends no request (`TryLoadFileInfoWithoutRequest`), for HTTP and S3.
- `WholeFile` in `pintaildb-httpfs/src/lib.rs` is the handle's copy and the query's downloads, for both handles.
- Tests: `a_server_that_ignores_ranges_is_downloaded_once_a_query` in `crates/pintaildb/tests/s3.rs` reads a
  Parquet file twice in a query from a server that ignores ranges: one HEAD and one GET, one warning, again for the
  next query; the error without the fallback; the size error against a stale metadata cache; S3's error, and S3 with
  `force_download`. `a_server_that_ignores_ranges_sends_the_file_once` still covers a handle with no query.

**Done, phase 665:** the region S3 redirects a glob to is passed to the files it finds, and C++'s region and throttle
warnings are logged.
- A requester keeps whether S3 redirected it (`region_redirected`). The objects a redirected glob lists go into the
  metadata cache with that region (`AppendMatchingFiles`' `s3_region`), and an S3 file opened or checked (`stats`)
  starts in the region its cache entry has (`InitializeFromCacheEntry`), so the files a glob found send no request to
  the wrong region. A HEAD or download after a redirect puts its region in the cache entry too (`GetCacheEntry`), so
  the database's cache (`enable_http_metadata_cache`) keeps it across queries.
- C++ hands the region to the handle with the file it found (`ExtendedOpenFileInfo`); here it goes through the cache,
  as the listing's size and ETag do, so it needs a metadata cache (every query has one) and an object the listing gave
  a size, ETag and last-modified time.
- A refreshed secret keeps the redirected region for the rest of the requester's requests (`preserve_region`), not
  only for the request that was redirected.
- `HttpLogger::warn` writes a warning to the statement's log (`PINTAILDB_LOG_WARNING`), an error with
  `warnings_as_errors`. Warnings, as C++'s:
  - `Read S3 file "…" from incorrect region "…" - retrying with updated region "…".` and the advice to set the region,
    for a file's HEAD and GETs (`RunHandle`);
  - `Ran S3 glob "…" ...` for a glob's listings (`ListFilesExtended`); writes, deletes and bulk deletes say nothing;
  - `S3 throttled listing requests for glob "…" - reducing concurrent list requests from N to M` when the window
    shrinks (`AdaptListWindow`). The pattern is shown without URL parameters, so a key given in the URL is not logged.
  - A region another thread already corrected is not warned of again (`SetSessionRegion`).
- Tests:
  - `globs_and_reads_pass_on_the_region_s3_names` in `crates/pintaildb/tests/s3.rs`: the test server counts requests
    signed for the wrong region; a glob's listing is redirected once and its files none, a file read alone once, a
    file the database's cache knows none, the warnings' text, nothing said with the right region, and a warning as an
    error.
  - `globs_list_by_directory_when_directories_are_dense` checks the throttle warning.
  - By hand against `s3://firebolt-core-us-east-1/test_data/tpch/parquet/` with `s3_region = 'eu-west-1'`: one 301
    on the glob's listing and none on the files it found, one on a file's HEAD read alone; the warnings word for word
    those of the C++ 2.0.1 CLI.

**Done, phase 444:** refresh of the `config` secrets, which hold a key (`S3SecretBuilder::SetRefresh` and
`SetRefreshInfo` of `create_secret_functions.cpp`).
- `REFRESH` (any value) keeps the options the secret was made with as its `refresh_info`, and sets `refresh=auto`;
  `REFRESH_INFO MAP {...}` keeps others. Both at once is C++'s "Can not set `refresh` and `refresh_info` at the
  same time" (`REFRESH` only counts when it is `auto`). A `refresh_info` with `SSE_C_KEY` in it is redacted.
- When S3 refuses the key, phase 375's refresh makes the secret again from `refresh_info`, now without binding the
  options, as C++'s `SecretManager::CreateSecret` does not: they reach the provider as given, so an unknown one is
  the provider's error inside the refresh's. The refreshed secret replaces the old one where it is stored, a
  persistent one in its file.
- A refresh that changed a key of `CredentialMaterialKeys` is logged at INFO: `Successfully refreshed secret: "s1",
  new key_id: ...`. The secret's name is quoted in that and in the refresh's error, as C++ prints an `Identifier`.
- A 400 whose S3 error code is `ExpiredToken`, `InvalidToken` or `TokenRefreshRequired` refreshes too
  (`IsAuthRefreshStatus`), as a 401 or 403 does; any other 400 does not.
- Tests: `config_secrets_refresh_when_s3_refuses_their_key` in `crates/pintaildb/tests/s3.rs`, after C++'s
  `secret_refresh.test` and `secret_refresh_persistent.test` (their S3 server is the test server here): a secret
  wrong at first and right once refreshed, with its log; `REFRESH 1`, refused again and not logged; a
  `REFRESH_INFO` the provider refuses; the conflict; a redacted `refresh_info`; the 400 codes on a read and a glob's
  listing, and a 400 that is not one of them; a persistent secret refreshed in its file and read again by a new
  database. The test server can answer a stale key with a 400 and a chosen code.
- Left: C++'s unit tests of a refresh racing a region correction, a refreshed endpoint's bulk delete limits, and one
  refresh shared by stale handles, which need its mock server's hooks; `RemoveFiles` grouping by refresh identity.

4a and 4b touch files under `execution/`, `planner/` and `storage/` in many places: they go in while no other
session holds those files, and other sessions merge main after each. The crate split of `CLAUDE.md` §1 is not
needed first: the trait sits in `pintaildb-common`, below every module that uses it.

## 7. Open questions

1. Settled in phase 281: port `httpfs`. Port `httpfs` (recommended above) or wrap `object_store`? The cost of the first is SigV4, listing XML and
   multipart, about 2–3k lines; the cost of the second is matching the C++ baseline's settings and errors around a library
   that has its own.
2. Settled in phase 281: yes, cloned to `../cpp-baseline-httpfs`. The `pintaildb-httpfs` source and tests: may it be fetched (a clone of a public GitHub repository) as the baseline
   for 4c–4e?
3. Settled in phase 329: MinIO's images are gone from Docker Hub and quay.io (its releases are source only), so it is
   built from the tag `RELEASE.2025-10-15T17-29-55Z` with Go into `~/.local/share/pintail-acceptance/bin/minio`,
   which the script runs. MinIO for the acceptance script: is its image already local, or may it be pulled?
4. Settled on 2026-12-20: only from its own configuration (phase 848, §4.4). Should the server allow `CREATE SECRET` by
   its users at all, or take credentials only from its own configuration?
5. A remote database's blocks: through the external file cache only (C++), or also a local disk cache, for a
   server that restarts often? (Phase 710 put remote files read by Parquet, CSV, JSON and blob readers in the
   external file cache, as C++ does; database blocks are not in it, as in C++.) (Phase 334 ported C++'s prefetch of adjacent blocks.)
   Settled in phase 725: also a local disk cache, PintailDB's own (C++ has none), off until
   `remote_block_cache_directory` names a folder, for database blocks only, at most `remote_block_cache_max_size`
   (10 GB by default).
6. Should credentials of the server's configuration also serve statements (`SELECT ... FROM 's3://bucket/...'`), and for
   which buckets, databases and users? Settled on 2026-12-20: yes, for chosen folders. `[[remote_files]]` lists them and the
   databases whose statements may read them (phase 850, §4.4).
