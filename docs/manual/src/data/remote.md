# Remote files and secrets

PintailDB reads files over HTTP(S), and reads and writes files in Amazon S3, S3-compatible stores, Google Cloud
Storage and Azure Blob Storage. This page shows the URL forms each store takes and its settings, and then secrets:
the named credentials that PintailDB picks for a URL. On a [server](../interfaces/server.md#remote-files-in-statements)
clients can't create secrets or give credentials in another way.

Support for all of these is built in: there is nothing to install or load.

## Files over HTTP(S)

Every function that reads a file also reads an `http://` or `https://` URL: `read_csv`, `read_json`,
`read_parquet`, `read_text`, `read_blob` and the others, and a URL in the `FROM` clause.

```sql,no-run
SELECT * FROM 'https://example.com/data/sales.parquet';
SELECT * FROM read_csv('https://example.com/data/sales.csv', header = true);
```

PintailDB does not download the whole file first. It asks the server for the file's size with a `HEAD` request,
and then reads only the parts it needs with range requests. For a Parquet file that means the footer and the
columns and row groups the query uses. A server that does not support range requests sends the whole file; PintailDB
keeps it in memory and reads from there.

To read several files, pass a list of URLs:

```sql,no-run
SELECT *
FROM read_parquet(
    ['https://example.com/2024.parquet', 'https://example.com/2025.parquet']
);
```

A plain web server cannot list a folder, so a glob pattern does not work on `http://` and `https://` URLs:

```sql
SELECT * FROM read_parquet('https://example.com/data/*.parquet');
```

```text
Invalid Input Error: Globs (`*`) for generic HTTP file is are not supported.
Consider `SET allow_asterisks_in_http_paths = true;` to allow this behaviour
```

With `SET allow_asterisks_in_http_paths = true`, a `*` in an HTTP URL is sent to the server as part of the path
instead.

Files over HTTP can only be read:

```sql
COPY (SELECT 1 AS x) TO 'https://example.com/out.csv';
```

```text
Not implemented Error: Writing to HTTP files not implemented
```

A server that needs a token or a header gets it from an `http` secret (see [Secrets](#secrets)) or from the
`extra_http_headers` setting. These headers are for the server in the URL: where it redirects a request to another
host, port or scheme, the file is read from there without them. If an `http://` URL leads to an `https://` one, use the
`https://` URL.

### HTTP settings

These settings apply to every remote file: HTTP, S3, GCS and R2.

| Setting | Type | Default | Meaning |
|---|---|---|---|
| `http_timeout` | UBIGINT | `30` | Timeout of a connection, read or write, in seconds |
| `http_retries` | UBIGINT | `3` | How often a request that fails is sent again; five times more if the server asks for fewer requests (`SlowDown`). A read of which nothing arrives for 5 seconds, or next to nothing while others go on, is sent again too, as often as this says; `0` turns both off |
| `http_retry_wait_ms` | UBIGINT | `100` | Time before the first retry, in milliseconds |
| `http_retry_backoff` | FLOAT | `4.0` | Factor the wait grows by with each retry |
| `http_keep_alive` | BOOLEAN | `true` | Keep connections open between requests |
| `extra_http_headers` | MAP(VARCHAR, VARCHAR) | NULL | Headers added to every request |
| `http_proxy` | VARCHAR | `HTTP_PROXY` | Proxy host; the default is the `HTTP_PROXY` environment variable |
| `http_proxy_username` | VARCHAR | | User name for the proxy |
| `http_proxy_password` | VARCHAR | | Password for the proxy |
| `force_download` | BOOLEAN | `false` | Download each file whole with one request, instead of range requests |
| `force_download_threshold` | UBIGINT | `0` | Download whole the files smaller than this many bytes |
| `auto_fallback_to_full_download` | BOOLEAN | `true` | Download the file whole when the server does not support range requests |
| `enable_http_metadata_cache` | BOOLEAN | `false` | Keep each file's size and modification time across queries, so a second query sends no `HEAD` |
| `allow_asterisks_in_http_paths` | BOOLEAN | `false` | Send `*` in an HTTP URL to the server, instead of the glob error |
| `ca_cert_file` | VARCHAR | | A certificate file to trust, for servers with a self-signed certificate |
| `unsafe_disable_etag_checks` | BOOLEAN | `false` | Do not fail when a file changes (its ETag changes) while a query reads it |

```sql
SET http_timeout = 60;
SET extra_http_headers = MAP {'X-Client': 'reporting'};
SELECT current_setting('extra_http_headers');
```

```text
┌───────────────────────────────────────┐
│ current_setting('extra_http_headers') │
│         map(varchar, varchar)         │
├───────────────────────────────────────┤
│ {X-Client=reporting}                  │
└───────────────────────────────────────┘
```

Each request to a remote store has to wait for its answer, so a Parquet file is read with many requests at once. How
many PintailDB finds out while it reads: it doubles the row groups it reads ahead, up to 32, for as long as the query
waits for data and each request stays about as fast. It goes back once the connection is full, and tries again later.
The files' data that waits to be used takes about an eighth of `memory_limit` at most, and no more than 64 MiB for each
thread; what the query makes of it comes on top. To choose the number of row groups yourself, set `read_ahead_depth`.

To see how many requests a query sends, run `EXPLAIN ANALYZE` on it. Once a connection has read or written a file over
HTTP or S3, a box above the plan gives the number of requests by method and the bytes received and sent. Retries count.

## Amazon S3

S3 files are `s3://bucket/key` URLs. `s3a://` and `s3n://` mean the same. You can read them like any other file,
use glob patterns, and write them with `COPY`.

```sql,no-run
SELECT * FROM 's3://my-bucket/sales/2025.parquet';
SELECT count(*) FROM read_csv('s3://my-bucket/logs/2025-*.csv');
```

### Credentials

Each request is signed with the credentials of the best [secret](#secrets) for its URL. The usual way is one S3
secret:

```sql,no-run
CREATE SECRET (
    TYPE s3,
    KEY_ID 'AKIA...',
    SECRET '...',
    REGION 'eu-west-1'
);
```

To use the credentials the AWS command-line tools use (environment, `~/.aws/credentials`, SSO, instance roles),
create the secret with `PROVIDER credential_chain`; see [The AWS credential chain](#the-aws-credential-chain).

Where no secret matches, PintailDB uses the `s3_*` settings, and where a setting is not set, these environment
variables:

| Setting | Environment variable |
|---|---|
| `s3_region` | `AWS_REGION`, else `AWS_DEFAULT_REGION` |
| `s3_access_key_id` | `AWS_ACCESS_KEY_ID` |
| `s3_secret_access_key` | `AWS_SECRET_ACCESS_KEY` |
| `s3_session_token` | `AWS_SESSION_TOKEN` |
| `s3_endpoint` | `PINTAILDB_S3_ENDPOINT` |
| `s3_use_ssl` | `PINTAILDB_S3_USE_SSL` |
| `s3_kms_key_id` | `PINTAILDB_S3_KMS_KEY_ID` |
| `s3_requester_pays` | `PINTAILDB_S3_REQUESTER_PAYS` |

With no credentials at all, requests are sent unsigned, which works for public buckets.

A request that S3 answers with "this bucket is in another region" is sent again to that region, so a wrong or
missing region costs one extra request rather than an error.

If S3 redirects a signed request to another of its own servers, the request is signed again for that one. Any other
redirect of a signed request is an error, so stores other than AWS can't redirect to another server. The error names that
server: if the bucket is there, set it as the secret's `ENDPOINT`.

### Globs

A glob pattern in an S3 URL lists the bucket. `*` matches any part of one path segment, and `**` matches any
number of segments:

```sql,no-run
SELECT * FROM read_parquet('s3://my-bucket/sales/*/*.parquet');
SELECT *
FROM read_parquet(
    's3://my-bucket/sales/**/*.parquet', hive_partitioning = true
);
SELECT * FROM glob('s3://my-bucket/sales/*.parquet');
```

PintailDB lists the keys from the part of the pattern before the first wildcard, so a pattern that starts with a
long fixed prefix lists less.

The bucket is listed a page of up to 1000 keys at a time, as the query needs files, so a query with a `LIMIT` may
list only the first page. A glob over folders named `key=value` is listed to its end first, because every value has a
say in the type of its column. To avoid that in a large bucket, give the types:

```sql,no-run
SELECT *
FROM read_parquet(
    's3://my-bucket/sales/*/*.parquet', hive_types = {'year': 'INTEGER'}
)
LIMIT 10;
```

A filter on those columns then also saves listing: with `WHERE year = 2025`, the files of other years are skipped, not
listed and left out afterwards. Both work the same way for Azure (`az://` and `abfss://`).

With the types given, a file whose folders have other keys is an error only when the query comes to it. `union_by_name = true` always
lists every file and reads the columns of each.

### Writing

`COPY ... TO` writes to S3. A file is uploaded as it is written: small files with one request, larger ones as a
multipart upload that is completed when the file is closed. Partitioned writes work too:

```sql,no-run
COPY (SELECT * FROM sales) TO 's3://my-bucket/exports/sales.parquet';
COPY (SELECT * FROM sales)
TO 's3://my-bucket/exports/sales' (FORMAT parquet, PARTITION_BY (year));
```

See [COPY](copy.md) for the options.

### S3 settings

| Setting | Type | Default | Meaning |
|---|---|---|---|
| `s3_region` | VARCHAR | NULL | Region of the bucket |
| `s3_access_key_id` | VARCHAR | NULL | Access key ID |
| `s3_secret_access_key` | VARCHAR | NULL | Secret access key |
| `s3_session_token` | VARCHAR | NULL | Session token, for temporary credentials |
| `s3_endpoint` | VARCHAR | NULL | Host (and port) to send requests to; the default is `s3.<region>.amazonaws.com` |
| `s3_url_style` | VARCHAR | `vhost` | `vhost` (`bucket.host/key`) or `path` (`host/bucket/key`) |
| `s3_use_ssl` | BOOLEAN | `true` | Use HTTPS |
| `s3_kms_key_id` | VARCHAR | NULL | KMS key for server-side encryption of written files |
| `s3_requester_pays` | BOOLEAN | `false` | Send the requester-pays header, for buckets whose reader pays |
| `s3_url_compatibility_mode` | BOOLEAN | `false` | Treat glob characters and `?` in S3 URLs as part of the key |
| `s3_use_global_endpoint` | BOOLEAN | `false` | Send requests for a bucket of unknown region to `s3.amazonaws.com` |
| `s3_version_id_pinning` | BOOLEAN | `false` | Read the object version a query first saw, even if the object is replaced meanwhile |
| `s3_uploader_max_filesize` | VARCHAR | `80GB` | Largest file a multipart upload must allow; sets the part size |
| `s3_uploader_max_parts_per_file` | UBIGINT | `10000` | Most parts of a multipart upload |
| `s3_url_scheme_aliases` | VARCHAR[] | `[]` | More URL schemes to treat as S3 (see below) |
| `gcs_user_project` | VARCHAR | NULL | Project billed for requester-pays GCS buckets |

The same values set in a secret take priority over the settings.

### Server-side encryption

To have S3 encrypt the files PintailDB writes with a KMS key (SSE-KMS), give the key in the secret's `KMS_KEY_ID`
or the `s3_kms_key_id` setting:

```sql,no-run
CREATE SECRET (
    TYPE s3,
    KEY_ID 'AKIA...',
    SECRET '...',
    KMS_KEY_ID 'arn:aws:kms:eu-west-1:111122223333:key/your-key-id',
    SCOPE 's3://encrypted-bucket'
);
```

To encrypt with a key of your own (SSE-C), give it as `SSE_C_KEY`: 32 bytes, base64-encoded. S3 needs the same key
to read the file back, so PintailDB sends it with every request to the secret's scope. SSE-C needs HTTPS, and
cannot be combined with `KMS_KEY_ID`. The key is checked when the secret is created:

```sql
CREATE SECRET (TYPE s3, KEY_ID 'AKIA...', SECRET '...', SSE_C_KEY 'not-a-key');
```

```text
Invalid Input Error: SSE_C_KEY must be a valid base64-encoded 256-bit key
```

### Other URL schemes

Some S3-compatible stores have URL schemes of their own, such as `oss://`. List them in `s3_url_scheme_aliases`
and PintailDB treats them as S3. An alias has no default endpoint, so the secret for it needs an `ENDPOINT` and a
`SCOPE`:

```sql,no-run
SET s3_url_scheme_aliases = ['oss'];
CREATE SECRET oss (
    TYPE s3,
    KEY_ID '...',
    SECRET '...',
    ENDPOINT 'oss-cn-hangzhou.aliyuncs.com',
    SCOPE 'oss://'
);
SELECT * FROM 'oss://my-bucket/data.parquet';
```

The schemes PintailDB already serves (`http`, `s3`, `gs`, `az`, ...) cannot be aliases.

## S3-compatible stores

Stores such as MinIO, Ceph or Cloudflare R2 speak the S3 protocol. Use `s3://` URLs and point the secret at the
store with `ENDPOINT`. Most of them want `URL_STYLE 'path'`. A MinIO server on your machine without TLS:

```sql,no-run
CREATE SECRET minio (
    TYPE s3,
    KEY_ID 'minio-user',
    SECRET 'minio-password',
    ENDPOINT 'localhost:9000',
    URL_STYLE 'path',
    USE_SSL false
);
SELECT * FROM 's3://my-bucket/data.parquet';
```

### Cloudflare R2

R2 has its own secret type and the `r2://` scheme. `ACCOUNT_ID` sets the endpoint
(`<account>.r2.cloudflarestorage.com`) and path-style URLs:

```sql,no-run
CREATE SECRET (
    TYPE r2,
    KEY_ID '...',
    SECRET '...',
    ACCOUNT_ID 'your-account-id'
);
SELECT * FROM 'r2://my-bucket/data.parquet';
```

An `r2://` URL with no `ACCOUNT_ID` or `ENDPOINT` is an error:

```sql
SELECT * FROM 'r2://my-bucket/data.parquet';
```

```text
IO Error: R2 requires an endpoint; set ACCOUNT_ID or ENDPOINT in the R2 secret
```

## Google Cloud Storage

Google Cloud Storage files are `gs://bucket/key` or `gcs://bucket/key` URLs. They are read, globbed and written
as S3 files are. Authenticate with an HMAC key (create one under *Cloud Storage > Settings > Interoperability*):

```sql,no-run
CREATE SECRET (
    TYPE gcs,
    KEY_ID 'GOOG1E...',
    SECRET '...'
);
SELECT * FROM 'gs://my-bucket/data.parquet';
```

Or with an OAuth access token, for example from `gcloud auth print-access-token`:

```sql,no-run
CREATE SECRET (TYPE gcs, BEARER_TOKEN 'ya29....');
```

A GCS secret also takes `USER_PROJECT`, the project billed for requester-pays buckets (with `REQUESTER_PAYS
true`), and `ENDPOINT`, for an emulator. Requests go to `storage.googleapis.com` by default, with path-style URLs.

## Azure Blob Storage

Azure files take these URL forms:

| URL | Meaning |
|---|---|
| `az://container/path` or `azure://container/path` | A blob of the account the secret or `azure_account_name` names |
| `az://account.blob.core.windows.net/container/path` | A blob, with the account in the URL |
| `abfss://container@account.dfs.core.windows.net/path` | A file of an ADLS Gen2 account (hierarchical namespace) |
| `abfss://container/path` | The same, with the account from the secret |

`abfs://` is the same as `abfss://`. All of them can be read, globbed and written with `COPY`.

The simplest secret holds a connection string, as the Azure portal shows it under *Access keys*:

```sql,no-run
CREATE SECRET (
    TYPE azure,
    CONNECTION_STRING 'DefaultEndpointsProtocol=https;AccountName=myaccount;AccountKey=...;EndpointSuffix=core.windows.net'
);
SELECT * FROM 'az://my-container/data.parquet';
```

A connection string with a SAS token in place of the account key works too. For a public container, give only the
account:

```sql,no-run
CREATE SECRET (TYPE azure, ACCOUNT_NAME 'myaccount');
```

To sign in with Microsoft Entra ID, use one of the other providers:

| Provider | Options | Signs in with |
|---|---|---|
| `config` (default) | `CONNECTION_STRING`, or `ACCOUNT_NAME` alone | An account key or SAS token in the connection string; with `ACCOUNT_NAME` alone, nothing (public access) |
| `credential_chain` | `CHAIN` | The first of the sources `CHAIN` lists, separated by `;`: `cli` (the `az login` of the Azure CLI), `env` (`AZURE_CLIENT_ID`, `AZURE_TENANT_ID`, `AZURE_CLIENT_SECRET`, ...), `managed_identity`, `workload_identity`, `default` (all of them). The default is `default` |
| `service_principal` | `TENANT_ID`, `CLIENT_ID`, and `CLIENT_SECRET` or `CLIENT_CERTIFICATE_PATH` | An app registration |
| `managed_identity` | `CLIENT_ID`, `OBJECT_ID` or `RESOURCE_ID` (optional) | The managed identity of the Azure machine |
| `access_token` | `ACCESS_TOKEN` | A token you got yourself |

Every provider also takes `ACCOUNT_NAME` and `ENDPOINT` (default `blob.core.windows.net`, or
`dfs.core.windows.net` for `abfss://`).

```sql,no-run
CREATE SECRET (
    TYPE azure,
    PROVIDER credential_chain,
    CHAIN 'cli;env',
    ACCOUNT_NAME 'myaccount'
);
```

Without a secret, PintailDB uses the `azure_*` settings:

| Setting | Type | Default | Meaning |
|---|---|---|---|
| `azure_storage_connection_string` | VARCHAR | NULL | Connection string |
| `azure_account_name` | VARCHAR | NULL | Storage account |
| `azure_endpoint` | VARCHAR | `blob.core.windows.net` | Endpoint of the account |
| `azure_credential_chain` | VARCHAR | NULL | Sources to sign in with, as `CHAIN` above; NULL for anonymous access |
| `azure_read_transfer_chunk_size` | BIGINT | `8388608` | Largest read of one request, in bytes |
| `azure_read_transfer_concurrency` | INTEGER | `5` | Requests one large read may send at a time |
| `azure_write_block_size` | UBIGINT | `8388608` | Size of the blocks a written file is uploaded in, in bytes (at most 4000 MiB) |
| `azure_write_staged_blocks_per_commit` | UBIGINT | `0` | Commit the uploaded blocks after this many; `0` commits once, when the file is closed |
| `azure_http_proxy` | VARCHAR | `HTTP_PROXY` | HTTP proxy for Azure requests, as `http://host:port`; the default is the `HTTP_PROXY` environment variable |
| `azure_proxy_user_name`, `azure_proxy_password` | VARCHAR | NULL | Credentials for the proxy |
| `azure_http_stats` | BOOLEAN | `false` | Whether `EXPLAIN ANALYZE` shows how many requests a query sent to Azure |
| `azure_http_logging` | BOOLEAN | `true` | Whether Azure requests appear in the HTTP log, when HTTP logging is on |
| `azure_http_logging_redact_query_params` | VARCHAR | `sig` | URL parameters whose values the log hides, separated by `;` |
| `azure_http_logging_redact_headers` | VARCHAR | `Authorization` | Headers whose values the log hides, separated by `;` |

A secret names its own proxy with `HTTP_PROXY`, `PROXY_USER_NAME` and `PROXY_PASSWORD`. Without `HTTP_PROXY` it uses the
environment variable, not `azure_http_proxy`; an empty one (`HTTP_PROXY ''`) means no proxy. Sign-in requests go through
the proxy too, apart from a managed identity's, which stay on the machine. `http_proxy` is not used for Azure.

To see the requests a query sends, log them:

```sql,no-run
CALL enable_logging('HTTP');
SELECT count(*) FROM 'az://my-container/data.parquet';
SELECT request.type, request.url, response.status FROM pintaildb_logs_parsed('HTTP');
```

To see only how many there were, run `SET azure_http_stats = true` and `EXPLAIN ANALYZE` the query. A box above the plan
gives the number of `HEAD`, `GET`, `PUT` and `POST` requests and the bytes received and sent. A `HEAD` adds the size of
its file to the bytes received, though the file isn't downloaded; a retry isn't counted.

For Azure, the two `redact` settings above decide what is hidden, not `redact_http_logs`. Keep `sig` and
`Authorization` in them, or the log will hold credentials. Sign-in requests are never logged.

Without any secret or setting, an `az://` URL fails:

```sql
SELECT * FROM 'az://my-container/data.parquet';
```

```text
Invalid Input Error: No valid Azure credentials found!
```

## Secrets

A secret is a named set of credentials and connection options for one kind of store. When PintailDB opens a
remote file, it looks for the secret that fits the URL best and uses its values. Secret values are never shown
back to you: listings replace them with `redacted`.

### CREATE SECRET

```sql,no-run
CREATE [OR REPLACE] [PERSISTENT | TEMPORARY] SECRET
    [IF NOT EXISTS] [name] [IN storage] (
    TYPE type,
    [PROVIDER provider,]
    [SCOPE 'prefix' | SCOPE ['prefix', ...],]
    option value, ...
);
```

`TYPE` says which store the secret is for, and `PROVIDER` how it gets its values; the other options depend on the
two. Option names and values of `TYPE` and `PROVIDER` are not case-sensitive.

```sql
CREATE SECRET my_s3 (
    TYPE s3,
    KEY_ID 'AKIAEXAMPLE',
    SECRET 'example-secret',
    REGION 'eu-west-1'
);
SELECT name, type, provider, persistent, storage, scope
FROM pintaildb_secrets();
```

```text
┌─────────┬─────────┬──────────┬────────────┬─────────┬───────────────────────────────┐
│  name   │  type   │ provider │ persistent │ storage │             scope             │
│ varchar │ varchar │ varchar  │  boolean   │ varchar │           varchar[]           │
├─────────┼─────────┼──────────┼────────────┼─────────┼───────────────────────────────┤
│ my_s3   │ s3      │ config   │ false      │ memory  │ ['s3://', 's3n://', 's3a://'] │
└─────────┴─────────┴──────────┴────────────┴─────────┴───────────────────────────────┘
```

A secret without a name is named after its type, as `__default_s3`. `OR REPLACE` replaces a secret of the same
name, and `IF NOT EXISTS` does nothing when there is one; without either, a second secret of one name is an error:

```sql
CREATE SECRET my_s3 (TYPE s3, KEY_ID 'AKIAOTHER', SECRET 'other-secret');
```

```text
Invalid Input Error: Temporary secret with name "my_s3" already exists!
```

An option the type does not have is an error too:

```sql
CREATE SECRET bad (TYPE s3, KEY 'AKIAEXAMPLE');
```

```text
Binder Error: Unknown parameter "key" for secret type "s3" with default provider "config"
```

### Secret types and providers

| Type | Providers | For URLs |
|---|---|---|
| `s3` | `config` (default), `credential_chain`, `none` | `s3://`, `s3a://`, `s3n://` |
| `r2` | `config` (default), `credential_chain`, `none` | `r2://` |
| `gcs` | `config` (default), `credential_chain`, `none` | `gs://`, `gcs://` |
| `azure` | `config` (default), `credential_chain`, `service_principal`, `managed_identity`, `access_token` | `az://`, `azure://`, `abfss://`, `abfs://` |
| `http` | `config` (default), `env` | every URL (`http://` and `https://` files) |
| `aws` | `credential_chain`, `none` | every URL |

`config` takes the values you give. `credential_chain` looks them up (see [The AWS credential
chain](#the-aws-credential-chain) and [Azure](#azure-blob-storage)). `none` makes a secret without credentials, so
requests to its scope go unsigned, for a public bucket. The `env` provider of `http` reads `http_proxy`,
`http_proxy_username` and `http_proxy_password` from the environment.

The options of the `config` provider of `s3`, `r2` and `gcs`:

| Option | Type | Meaning |
|---|---|---|
| `KEY_ID` | VARCHAR | Access key ID (for GCS, the HMAC key's access ID) |
| `SECRET` | VARCHAR | Secret access key |
| `REGION` | VARCHAR | Region |
| `SESSION_TOKEN` | VARCHAR | Session token, for temporary credentials |
| `ENDPOINT` | VARCHAR | Host (and port) to send requests to |
| `URL_STYLE` | VARCHAR | `vhost` or `path` |
| `USE_SSL` | BOOLEAN | Use HTTPS (default `true`) |
| `KMS_KEY_ID` | VARCHAR | KMS key for server-side encryption |
| `URL_COMPATIBILITY_MODE` | BOOLEAN | No globs in the URLs of this secret |
| `REQUESTER_PAYS` | BOOLEAN | Send the requester-pays header |
| `HTTP_PROXY`, `HTTP_PROXY_USERNAME`, `HTTP_PROXY_PASSWORD` | VARCHAR | A proxy for this secret's requests |
| `EXTRA_HTTP_HEADERS` | MAP(VARCHAR, VARCHAR) | Headers added to every request |
| `SSE_C_KEY` | VARCHAR | `s3` only: a customer key for SSE-C, base64 of 32 bytes |
| `ACCOUNT_ID` | VARCHAR | `r2` only: the account, which sets the endpoint |
| `BEARER_TOKEN` | VARCHAR | `gcs` only: an OAuth access token, in place of an HMAC key |
| `USER_PROJECT` | VARCHAR | `gcs` only: the project billed for requester-pays buckets |

The `http` secret takes `BEARER_TOKEN` (sent as `Authorization: Bearer ...`), `EXTRA_HTTP_HEADERS`, `HTTP_PROXY`,
`HTTP_PROXY_USERNAME` and `HTTP_PROXY_PASSWORD`. Give it a scope, so the token goes only to the server it is for. A
redirect to another server does not take the token along, and an `Authorization` in `EXTRA_HTTP_HEADERS` or in the
setting `extra_http_headers` is sent in its place. Use `https://`: over `http://` the token can be read on the way.

```sql
CREATE SECRET api (
    TYPE http,
    BEARER_TOKEN 'example-token',
    SCOPE 'https://api.example.com/'
);
```

`pintaildb_secret_types()` lists the types, and `pintaildb_secret_type_parameters()` the options of each type and
provider:

```sql
SELECT name, parameter_type
FROM pintaildb_secret_type_parameters()
WHERE type = 'r2' AND provider = 'config'
LIMIT 4;
```

```text
┌───────────────┬────────────────┐
│     name      │ parameter_type │
│    varchar    │    varchar     │
├───────────────┼────────────────┤
│ key_id        │ VARCHAR        │
│ secret        │ VARCHAR        │
│ region        │ VARCHAR        │
│ session_token │ VARCHAR        │
└───────────────┴────────────────┘
```

### Scope: which secret a URL uses

A secret's `SCOPE` is a list of URL prefixes. With no `SCOPE`, a secret gets the prefixes of its type, as in the
table above. To open a file, PintailDB takes the secrets of the type the URL needs whose scope is a prefix of the
URL, and uses the one with the longest matching prefix. So a secret for one bucket wins over a general one:

```sql
CREATE SECRET logs (
    TYPE s3,
    KEY_ID 'AKIALOGS',
    SECRET 'logs-secret',
    SCOPE 's3://company-logs'
);
```

`which_secret(url, type)` shows the secret a URL would use:

```sql
SELECT * FROM which_secret('s3://company-logs/2025/01.csv', 's3');
SELECT * FROM which_secret('s3://other-bucket/data.parquet', 's3');
```

```text
┌─────────┬────────────┬─────────┐
│  name   │ persistent │ storage │
│ varchar │  varchar   │ varchar │
├─────────┼────────────┼─────────┤
│ logs    │ TEMPORARY  │ memory  │
└─────────┴────────────┴─────────┘
┌─────────┬────────────┬─────────┐
│  name   │ persistent │ storage │
│ varchar │  varchar   │ varchar │
├─────────┼────────────┼─────────┤
│ my_s3   │ TEMPORARY  │ memory  │
└─────────┴────────────┴─────────┘
```

`SCOPE` takes a list too: `SCOPE ['s3://bucket-a', 's3://bucket-b']`. When two secrets match with prefixes of the
same length, a temporary secret wins over a persistent one, and then the name that sorts first.

### Listing secrets

`pintaildb_secrets()` lists the secrets, one row each. `secret_string` shows all of a secret's values, with the
secret ones (`SECRET`, `SESSION_TOKEN`, `SSE_C_KEY`, `BEARER_TOKEN`, `CONNECTION_STRING`, `CLIENT_SECRET`,
proxy passwords, extra headers, ...) replaced by `redacted`:

```sql
SELECT name, secret_string FROM pintaildb_secrets() WHERE name = 'logs';
```

```text
┌─────────┬─────────────────────────────────────────────────────────────────────────────────────────────────────────────┐
│  name   │                                                secret_string                                                │
│ varchar │                                                   varchar                                                   │
├─────────┼─────────────────────────────────────────────────────────────────────────────────────────────────────────────┤
│ logs    │ name=logs;type=s3;provider=config;serializable=true;scope=s3://company-logs;key_id=AKIALOGS;secret=redacted │
└─────────┴─────────────────────────────────────────────────────────────────────────────────────────────────────────────┘
```

`pintaildb_secrets(redact := false)` shows the values, but only where `allow_unredacted_secrets` was set to
`true` before the first use of a secret, as at the start of a script:

```bash,run
pintaildb -c "
SET allow_unredacted_secrets = true;
CREATE SECRET s (TYPE s3, KEY_ID 'AKIAEXAMPLE', SECRET 'example-secret');
SELECT secret_string FROM pintaildb_secrets(redact := false);"
```

```text
┌─────────────────────────────────────────────────────────────────────────────────────────────────────────────────────┐
│                                                    secret_string                                                    │
│                                                       varchar                                                       │
├─────────────────────────────────────────────────────────────────────────────────────────────────────────────────────┤
│ name=s;type=s3;provider=config;serializable=true;scope=s3://,s3n://,s3a://;key_id=AKIAEXAMPLE;secret=example-secret │
└─────────────────────────────────────────────────────────────────────────────────────────────────────────────────────┘
```

### Temporary and persistent secrets

A secret is temporary by default: it lives in memory (storage `memory`) and is gone when PintailDB stops.
`CREATE PERSISTENT SECRET` stores it in a file instead (storage `local_file`), and PintailDB loads it again at each
start:

```sql
CREATE PERSISTENT SECRET warehouse (
    TYPE s3,
    KEY_ID 'AKIAWAREHOUSE',
    SECRET 'warehouse-secret',
    SCOPE 's3://warehouse'
);
```

Each persistent secret is one file, `<name>.pintaildb_secret`, in `~/.pintaildb/stored_secrets`. The file can be
read only by your user, but the values in it are not encrypted. A new session finds the secret there:

```bash,run
ls ~/.pintaildb/stored_secrets
pintaildb -c "SELECT name, persistent, storage FROM pintaildb_secrets()"
```

```text
warehouse.pintaildb_secret
┌───────────┬────────────┬────────────┐
│   name    │ persistent │  storage   │
│  varchar  │  boolean   │  varchar   │
├───────────┼────────────┼────────────┤
│ warehouse │ true       │ local_file │
└───────────┴────────────┴────────────┘
```

`CREATE SECRET name IN local_file (...)` is the same as `CREATE PERSISTENT SECRET`, and `CREATE TEMPORARY SECRET`
or `IN memory` makes a temporary one. These settings control the storages. Each must be set before the first
statement that uses a secret, or it is an error:

| Setting | Default | Meaning |
|---|---|---|
| `secret_directory` | `~/.pintaildb/stored_secrets` | Folder of the persistent secrets |
| `allow_persistent_secrets` | `true` | Allow `CREATE PERSISTENT SECRET`, and load the stored secrets |
| `default_secret_storage` | `local_file` | Storage of `CREATE PERSISTENT SECRET` |
| `allow_unredacted_secrets` | `false` | Allow `pintaildb_secrets(redact := false)` |

```sql
SET secret_directory = 'team_secrets';
CREATE PERSISTENT SECRET shared (
    TYPE s3,
    KEY_ID 'AKIASHARED',
    SECRET 'shared-secret'
);
SELECT name, persistent, storage FROM pintaildb_secrets() ORDER BY name;
```

```text
┌─────────┬────────────┬────────────┐
│  name   │ persistent │  storage   │
│ varchar │  boolean   │  varchar   │
├─────────┼────────────┼────────────┤
│ shared  │ true       │ local_file │
└─────────┴────────────┴────────────┘
```

```sql
SET secret_directory = 'other';
```

```text
Invalid Input Error: Changing Secret Manager settings after the secret manager is used is not allowed!
```

With `enable_external_access` off, a remote file listed in `allowed_paths` can still fail with `Cannot access directory
"…/stored_secrets"`: PintailDB loads the stored secrets before it reads a remote file. If you need none of them, turn
them off:

```sql,no-run
SET allow_persistent_secrets = false;
SET allowed_paths = ['https://example.com/data.csv'];
SET enable_external_access = false;
SELECT * FROM 'https://example.com/data.csv';
```

If you do need them, add their folder to `allowed_directories` before you turn external access off. Queries can then
read the files in it too, with the keys in them.

### DROP SECRET

`DROP SECRET` removes a secret; for a persistent one, it deletes its file too.

```sql,no-run
DROP [PERSISTENT | TEMPORARY] SECRET [IF EXISTS] name [FROM storage];
```

When secrets of one name are in two storages, say which one with `PERSISTENT`, `TEMPORARY` or `FROM storage`:

```sql
CREATE SECRET shared (TYPE s3, KEY_ID 'AKIATEMP', SECRET 'temp-secret');
DROP SECRET shared;
```

```text
Invalid Input Error: Ambiguity found for secret name "shared", secret occurs in multiple storages: [local_file,memory] Please specify which secret to drop using: 'DROP <PERSISTENT|TEMPORARY> SECRET [FROM <storage>]'.
```

```sql
DROP PERSISTENT SECRET shared;
DROP SECRET shared FROM memory;
SELECT name, storage FROM pintaildb_secrets();
```

```text
┌─────────┬─────────┐
│  name   │ storage │
│ varchar │ varchar │
└─────────┴─────────┘
       0 rows
```

Dropping a secret that does not exist is an error, unless you add `IF EXISTS`:

```sql
DROP SECRET IF EXISTS shared;
DROP SECRET shared;
```

```text
Invalid Input Error: Failed to remove non-existent secret with name "shared"
```

## The AWS credential chain

`PROVIDER credential_chain` makes a secret of the credentials found where the AWS command-line tools and SDKs look
for them. It is available for the `s3`, `r2`, `gcs` and `aws` types. The lookup is done once, when the secret is
created, and the secret then holds the credentials found.

`CHAIN` lists the sources to try, separated by `;`, in order:

| Source | Reads |
|---|---|
| `env` | `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN` |
| `config` | The profile's keys in `~/.aws/credentials` and `~/.aws/config`; a profile with `role_arn` assumes that role |
| `process` | The profile's `credential_process` command |
| `sso` | The token `aws sso login` saved for the profile |
| `sts` | Assumes the role `ASSUME_ROLE_ARN` with STS |
| `web_identity` | `AssumeRoleWithWebIdentity`, with `WEB_IDENTITY_TOKEN_FILE` or `AWS_WEB_IDENTITY_TOKEN_FILE` |
| `container` | The container credentials endpoint (ECS tasks, EKS Pod Identity) |
| `instance` | The instance metadata service of an EC2 machine |

Without `CHAIN`, the sources are tried in the order the AWS SDKs use: `env`, `config`, `process`, `web_identity`,
`sso`, then `container` or `instance`.

The other options:

| Option | Meaning |
|---|---|
| `PROFILE` | The profile to read; the default is `AWS_PROFILE`, else `default` |
| `REGION` | The region; the default is the `s3_region` setting, `AWS_REGION`, `AWS_DEFAULT_REGION`, then the profile's `region` |
| `ASSUME_ROLE_ARN`, `EXTERNAL_ID`, `SESSION_NAME` | The role to assume, for `config` and `sts` |
| `WEB_IDENTITY_TOKEN_FILE` | The token file for `web_identity` |
| `VALIDATION` | `exists` (the default): no credentials found is an error. `none`: create the secret anyway |
| `ENDPOINT`, `URL_STYLE`, `USE_SSL`, `KEY_ID`, `SECRET`, `SESSION_TOKEN`, `ACCOUNT_ID` | As for `config`; a value given wins over the one found |

With a credentials file like this one:

```bash,run
mkdir -p ~/.aws
cat > ~/.aws/credentials <<'EOF'
[analytics]
aws_access_key_id = AKIAEXAMPLEKEY
aws_secret_access_key = example-secret-key
EOF
cat > ~/.aws/config <<'EOF'
[profile analytics]
region = us-west-2
EOF
```

a secret of the `analytics` profile is:

```sql
CREATE SECRET analytics (
    TYPE s3,
    PROVIDER credential_chain,
    CHAIN 'config',
    PROFILE 'analytics'
);
SELECT secret_string FROM pintaildb_secrets() WHERE name = 'analytics';
```

```text
┌──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────┐
│                                                                                            secret_string                                                                                             │
│                                                                                               varchar                                                                                                │
├──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────┤
│ name=analytics;type=s3;provider=credential_chain;serializable=true;scope=s3://,s3n://,s3a://;endpoint=s3.amazonaws.com;key_id=AKIAEXAMPLEKEY;region=us-west-2;secret=redacted;session_token=redacted │
└──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────┘
```

When the chain finds nothing, `CREATE SECRET` fails:

```sql
CREATE SECRET from_env (TYPE s3, PROVIDER credential_chain, CHAIN 'env');
```

```text
Invalid Configuration Error: Secret Validation Failure: during `create` using the following:
Profile: 'default'
Credential Chain: 'env'
```

### Default AWS credentials

`LOAD aws` adds two secrets that take their credentials from the default chain: `__aws_default` (type `aws`) and
`__aws_default_s3` (type `s3`). They are looked up the first time a URL needs them, and any secret you create that
matches the URL wins over them. After `LOAD aws`, set `aws_default_credentials` to `false` to stop them being used.

```sql
LOAD aws;
SELECT name, type, provider, storage FROM pintaildb_secrets() ORDER BY name;
```

```text
┌──────────────────┬─────────┬──────────────────┬─────────────┐
│       name       │  type   │     provider     │   storage   │
│     varchar      │ varchar │     varchar      │   varchar   │
├──────────────────┼─────────┼──────────────────┼─────────────┤
│ __aws_default    │ aws     │ lazy             │ aws_default │
│ __aws_default_s3 │ s3      │ lazy             │ aws_default │
│ analytics        │ s3      │ credential_chain │ memory      │
│ warehouse        │ s3      │ config           │ local_file  │
└──────────────────┴─────────┴──────────────────┴─────────────┘
```

`provider` is `lazy` until the first lookup.
