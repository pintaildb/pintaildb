# pintaildb-aws: design

For people working on the crate. To use it, see [`README.md`](README.md).

Finds AWS credentials and the region the way the AWS SDKs do, for the `credential_chain` secret provider. SQL users
write `CREATE SECRET (TYPE s3, PROVIDER credential_chain)`, optionally with `CHAIN 'env;config;sts'`, `PROFILE`,
`ASSUME_ROLE_ARN` or `REGION`, and get keys read from the environment, the `~/.aws` profiles, a
`credential_process`, SSO, STS AssumeRole or AssumeRoleWithWebIdentity, the container endpoint or the instance
metadata. The crate only returns credentials and a region (`resolve`); `pintaildb-database` turns them into the secret
(`secret/aws_secrets.rs`), and the S3 file system of `pintaildb-httpfs` signs requests with it. The crate also
registers `load_aws_credentials()`, which fails with a message pointing to the `credential_chain` secret. It uses
`pintaildb-httpfs`'s HTTP client for every call it makes and `pintaildb-core` only to register that function.

## How a secret is resolved

```
CREATE SECRET options ──► ChainRequest
                            │  chain::resolve
                            ▼
            region: REGION → s3_region → AWS_REGION / AWS_DEFAULT_REGION → profile's region
            providers: CHAIN 'a;b;c' in that order, or default_chain:
              env → profile keys → credential_process → web identity → SSO → container | instance
                            │  first provider that gives both keys wins
                            ▼
                          Resolved { credentials, region, chain, profile }
```

## Design

**A provider gives credentials or nothing.** Each `Provider` variant (`providers.rs`) returns `Option<Credentials>`:
a missing file, an endpoint that does not answer or an error from STS all mean "nothing here", and the chain moves
to the next provider. Only the checks of the secret's own options (an unknown chain name, a role without the
options it needs, external access turned off) are errors, raised before any provider runs. Whether finding nothing
is an error is the secret's `VALIDATION` option.

**The providers are a few HTTP calls, so they are written here.** STS, the SSO portal, the container endpoint and
IMDSv2 are each one or two requests, sent through `pintaildb-httpfs`'s client with a short timeout and one retry
(`lib.rs`). STS requests are form POSTs signed with SigV4 by `sign` in `lib.rs`. The shared `config` and
`credentials` files are parsed by `profile.rs`, and SSO reads the token `aws sso login` cached under
`~/.aws/sso/cache`. Every endpoint can be redirected through the standard `AWS_*` variables, which the tests use.

**Nothing reads the machine directly.** Providers read environment variables and the home directory through
`Environment`: `Environment::system()` is the process's, `Environment::fixed` is a set given by a test, and
`set_system_environment` swaps the system one out for tests of the secrets in other crates. So no test reads the
credentials of the machine it runs on.

## Where to add things

| To add | Start in |
|---|---|
| a credential provider | a `Provider` variant and its function in `src/providers.rs`; its `CHAIN` name in `custom_chain` and, if the SDKs have it by default, `default_chain` in `src/chain.rs` |
| a profile key | `src/profile.rs`, read where the provider needs it |
| a secret option | `ChainRequest` in `src/chain.rs`, filled in `pintaildb-database`'s `secret/aws_secrets.rs` |

## Files

Every source and test file, with what it holds.

| File | What it does |
|---|---|
| `src/lib.rs` | `Credentials`, `Environment` (`system`, `fixed`, `set_system_environment`), `DEFAULT_CREDENTIALS_SETTING`, `LOAD_AWS_CREDENTIALS_REMOVED`; the HTTP helpers (`http_get`, `http_put`, `http_post_form`), SigV4 `sign`, ISO 8601 times, hex and URL encoding |
| `src/chain.rs` | `ChainRequest`, `Resolved`, `resolve`: checks the secret's options, resolves the region (`resolve_region`) and runs the default or a custom chain (`default_chain`, `config_profile`) |
| `src/providers.rs` | `Provider` and its `credentials`: environment, profile keys, `credential_process`, SSO, STS AssumeRole and AssumeRoleWithWebIdentity, IMDSv2, `ContainerEndpoint` |
| `src/profile.rs` | `ProfileFile`: parses `~/.aws/config` and `~/.aws/credentials` (`[default]`, `[profile x]`, `[sso-session x]`); `profile_name`, `merged_profile` and the file paths |
| `src/functions.rs` | `register`: adds `load_aws_credentials()`, which fails with a message pointing to a `credential_chain` secret |
| `tests/chain.rs` | each provider against a fixed `Environment`, files in a temporary home and local mock endpoints |
