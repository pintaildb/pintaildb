# pintaildb-azure: design

For people working on the crate. To use it, see [`README.md`](README.md).

The Azure file systems of PintailDB: `AzureBlobFileSystem` for Blob Storage (`az://`, `azure://`) and
`AzureDfsFileSystem` for ADLS Gen2 (`abfss://`, `abfs://`). With them SQL users can read, glob and `COPY ... TO`
Azure paths, authenticated by an `azure` secret or the `azure_*` settings (`SETTINGS`). The crate talks to the Blob
and DFS REST APIs itself and signs every request with Shared Key, a SAS token or a Microsoft Entra ID bearer token.
Requests go through the HTTP client of `pintaildb-httpfs`, so they get its connection reuse, retries and timeouts.
`pintaildb-database` registers both file systems in every new database and defines the `azure` secret type
(`secret/azure_secrets.rs`), which this crate reads.

## How a request is made

```
path ──► url::parse_url ──► account, container, blob path
           │
           ▼
         account::connect_blob / connect_dfs
           │  best `azure` secret for the path (or the settings)
           │  → service URL + Credential (SharedKey | Sas | Token | Anonymous)
           ▼
         rest::send ──► x-ms-* headers, Authorization signed here ──► pintaildb-httpfs client
                                                                    ──► StorageError from the XML / JSON body
```

## Design

**The REST calls are few, so they are written here.** A read is a HEAD and range GETs; a glob is `List Blobs` or
`List Paths`; a write is a handful of `PUT`/`PATCH` calls. `rest.rs` builds the Shared Key string to sign and the
HMAC-SHA256 signature, `blob.rs` and `dfs.rs` make the calls, and `xml.rs` reads Blob Storage's listings and errors
(ADLS Gen2 answers in JSON). The crate is `#![forbid(unsafe_code)]`.

**Tokens are asked for late and kept across queries.** `account.rs` only decides which `TokenSource` a path uses
(client secret, client certificate, workload identity, managed identity, environment, Azure CLI, or a chain of
them from `CHAIN` / `azure_credential_chain`). The first request asks the source for a token, so an identity
provider's error shows up as the file system's "could not open file" error. `CachedToken` keeps each token, keyed by
a description of its source with any secret hashed, until five minutes before it expires.

**Large reads are split and run in parallel.** A read handle splits each `read_at` into range GETs of
`azure_read_transfer_chunk_size` (8 MiB by default) and sends up to `azure_read_transfer_concurrency` (5 by default)
of them at once on scoped threads. There is no read buffer: as with the other remote file systems, read-ahead and
caching are left to the callers.

**Writes follow each service's model.** On Blob Storage a file is a block blob: every `azure_write_block_size`
bytes (8 MiB by default) become a staged block (`Put Block`), and `sync` commits the list (`Put Block List`), also
every `azure_write_staged_blocks_per_commit` blocks where that is set. On ADLS Gen2 bytes are appended at the end of
the file (`PATCH ?action=append`) and made visible by a flush (`PATCH ?action=flush`). Blob Storage has no
directories, so a "directory" exists when some blob name starts with it; ADLS Gen2 has real ones, and a glob walks
them.

**Listings feed the metadata cache.** The size, ETag and last-modified time a listing returns go into the opener's
metadata cache, so opening each file a glob found sends no HEAD.

**Requests go through a proxy and into the HTTP log as Azure's settings say.** `transport` in `account.rs` reads the
secret's `http_proxy` or `azure_http_proxy` (else `HTTP_PROXY`), and gives the requests a `NamedRedaction`: the log
hides the URL parameters and headers that `azure_http_logging_redact_*` name, and not what `redact_http_logs` says.
Token requests use the proxy too, but for a managed identity's, and are never logged.

## Where to add things

| To add | Start in |
|---|---|
| a credential provider | a `TokenSource` in `src/credentials.rs`, its name in `chain_credential`, and the secret provider in `src/account.rs` |
| a setting | `SETTINGS` in `src/lib.rs`, read in `Options::from_opener` or `src/account.rs` |
| a Blob or DFS call | `src/blob.rs` or `src/dfs.rs`, sent with `rest::send`; the mock in `src/test_server.rs` |

## Files

Every source file, with what it holds.

| File | What it does |
|---|---|
| `src/lib.rs` | `SETTINGS` and `setting_default` (the `azure_*` settings), `Options::from_opener`, `Properties`, and the read handle both file systems share (chunked, concurrent range GETs) |
| `src/url.rs` | `parse_url`, `ParsedUrl`, `BLOB_PREFIXES`, `DFS_PREFIXES`: splits short and fully qualified Azure paths into account, container and path |
| `src/account.rs` | `Account`, `connect_blob`, `connect_dfs`, `lookup_secret`: picks the service URL and credential for a path from the best `azure` secret or the settings; `default_secret_scope` |
| `src/credentials.rs` | `Credential` (Shared Key, SAS, bearer, anonymous), the `TokenSource` trait and its sources (`ClientSecret`, `ClientCertificate`, `WorkloadIdentity`, `ManagedIdentity`, `Environment`, `AzureCli`, `Chain`), `CachedToken` |
| `src/rest.rs` | `send`: signs and sends one request (`API_VERSION`, `string_to_sign`, `shared_key_authorization`) and turns failures into `StorageError` / `RequestFailure` |
| `src/blob.rs` | `AzureBlobFileSystem`: properties, `List Blobs` globs, block-blob writes (`Put Block`, `Put Block List`), deletes and existence checks |
| `src/dfs.rs` | `AzureDfsFileSystem`: properties, `List Paths` directory walks (`parse_paths`), writes by append and flush, deletes |
| `src/glob.rs` | `Glob`, the files a glob names, listed as they are asked for and without the directories a filter rules out; `Lister`, the listing calls `blob.rs` and `dfs.rs` give it |
| `src/xml.rs` | `parse_listing`, `parse_error`, `block_list`: Blob Storage listing and error XML, and the block list body |
| `src/test_server.rs` | `TestServer` (feature `test-server`): a mock storage account with Blob and DFS calls, an Entra ID token endpoint and a managed identity endpoint, checking every signature |
