// Ported from azure-ext/src/azure_secret.cpp (`CreateAzureSecretFunctions`), at the commit
// cpp-baseline/.github/config/extensions/azure.cmake pins @ rust-port-baseline
//
//! The `azure` secret type of the azure extension, which is compiled in (feature `azure`), with its providers:
//! `config` (the default: a connection string, or an account read anonymously), `credential_chain`,
//! `managed_identity`, `service_principal` and `access_token`. Each copies the options it takes into the secret,
//! and redacts the secret ones; the file systems (pintaildb-azure) read them by the provider.

use super::default_secrets::{CreateSecretFunction, CreateSecretInput, SecretType};
use super::key_value::KeyValueSecret;
use pintaildb_common::Result;
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;

/// `COMMON_OPTIONS`: the proxy and the storage account.
const COMMON_OPTIONS: [&str; 5] = [
    "http_proxy",
    "proxy_user_name",
    "proxy_password",
    "account_name",
    "endpoint",
];

/// The provider-specific options, and those of them redacted.
const PROVIDERS: [(&str, &[&str], &[&str]); 5] = [
    ("config", &["connection_string"], &["connection_string"]),
    ("credential_chain", &["chain"], &[]),
    ("managed_identity", &["client_id", "object_id", "resource_id"], &[]),
    (
        "service_principal",
        &["tenant_id", "client_id", "client_secret", "client_certificate_path"],
        &["client_secret", "client_certificate_path"],
    ),
    ("access_token", &["access_token"], &["access_token"]),
];

/// `RegisterSecretType`: `azure`, with `config` its default provider.
pub fn secret_types() -> Vec<SecretType> {
    vec![SecretType {
        name: "azure",
        default_provider: "config",
        extension: "azure",
    }]
}

/// The providers, each with its options and `RegisterCommonSecretParameters`'s.
pub fn secret_functions() -> Vec<CreateSecretFunction> {
    PROVIDERS
        .iter()
        .map(|(provider, options, _)| CreateSecretFunction {
            secret_type: "azure",
            provider,
            function: create_azure_secret,
            named_parameters: options
                .iter()
                .chain(
                    [
                        "account_name",
                        "endpoint",
                        "http_proxy",
                        "proxy_user_name",
                        "proxy_password",
                    ]
                    .iter(),
                )
                .map(|name| (*name, LogicalType::VARCHAR))
                .collect(),
        })
        .collect()
}

/// `CreateAzureSecretFrom*`: the options of the common and the provider's set copied, the secret ones redacted;
/// with no scope, the azure file systems' prefixes.
fn create_azure_secret(input: &CreateSecretInput) -> Result<KeyValueSecret> {
    let scope = if input.scope.is_empty() {
        pintaildb_azure::account::default_secret_scope()
    } else {
        input.scope.clone()
    };
    let mut secret = KeyValueSecret::new(scope, &input.secret_type, &input.provider, &input.name);
    let (_, options, redacted) = PROVIDERS
        .iter()
        .find(|(provider, _, _)| provider.eq_ignore_ascii_case(&input.provider))
        .copied()
        .unwrap_or(("", &[], &[]));
    for key in COMMON_OPTIONS.iter().chain(options.iter()) {
        if let Some((_, value)) = input.options.iter().find(|(name, _)| name.eq_ignore_ascii_case(key)) {
            // the options are VARCHAR (the binder casts what is given)
            let text = if value.is_null() {
                value.clone()
            } else {
                Value::varchar(value.try_to_string()?)
            };
            secret.set(key, text);
        }
    }
    secret.redact_keys = std::iter::once(&"proxy_password")
        .chain(redacted.iter())
        .map(|key| key.to_string())
        .collect();
    Ok(secret)
}
