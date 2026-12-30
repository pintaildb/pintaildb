// Ported from cpp-baseline/src/main/secret/default_secrets.cpp and
// cpp-baseline/src/include/pintaildb/main/secret/default_secrets.hpp @ rust-port-baseline
//
//! The secret types and providers C++ core registers itself: the `http` type, with the `config`
//! and `env` providers. Every other type lives in an extension; httpfs's S3 types are compiled in
//! (`s3_secrets.rs`, feature `httpfs`).

use super::key_value::KeyValueSecret;
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;

/// `SecretType`: a type of secret, and the provider used when none is given.
#[derive(Debug, Clone)]
pub struct SecretType {
    pub name: &'static str,
    pub default_provider: &'static str,
    /// the extension that registered it; empty for core
    pub extension: &'static str,
}

/// `CreateSecretInput`: what a provider makes a secret from.
#[derive(Debug, Clone)]
pub struct CreateSecretInput {
    pub secret_type: String,
    pub provider: String,
    pub name: String,
    pub scope: Vec<String>,
    /// by the lower-case option name
    pub options: Vec<(String, Value)>,
    /// what of the connection the provider may read (the `ClientContext` C++ passes)
    #[cfg_attr(not(feature = "aws"), allow(dead_code, reason = "only the aws secrets read it"))]
    pub settings: super::SecretSettings,
}

impl CreateSecretInput {
    fn option(&self, key: &str) -> Option<&Value> {
        self.options
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value)
    }
}

/// `CreateSecretFunction`: a provider of a secret type, with the parameters it takes.
#[derive(Debug, Clone)]
pub struct CreateSecretFunction {
    pub secret_type: &'static str,
    pub provider: &'static str,
    pub function: fn(&CreateSecretInput) -> pintaildb_common::Result<KeyValueSecret>,
    /// `named_parameters`, in the order they are registered
    pub named_parameters: Vec<(&'static str, LogicalType)>,
}

/// `CreateHTTPSecretFunctions::GetRedactedKeys`.
pub const HTTP_REDACTED_KEYS: [&str; 3] = ["http_proxy_password", "bearer_token", "extra_http_headers"];

/// The options both HTTP providers take, in the order the secret is filled from them.
const HTTP_OPTIONS: [&str; 6] = [
    "verify_ssl",
    "http_proxy",
    "http_proxy_password",
    "http_proxy_username",
    "extra_http_headers",
    "bearer_token",
];

/// `CreateHTTPSecretFunctions::GetDefaultSecretTypes`.
/// With the `httpfs` feature, the S3 types of the compiled-in extension follow.
pub fn default_secret_types() -> Vec<SecretType> {
    #[allow(unused_mut)]
    let mut types = vec![SecretType {
        name: "http",
        default_provider: "config",
        extension: "",
    }];
    #[cfg(feature = "httpfs")]
    types.extend(super::s3_secrets::secret_types());
    #[cfg(feature = "azure")]
    types.extend(super::azure_secrets::secret_types());
    types
}

/// `CreateHTTPSecretFunctions::GetDefaultSecretFunctions`.
pub fn default_secret_functions() -> Vec<CreateSecretFunction> {
    let parameters = || {
        vec![
            ("verify_ssl", LogicalType::BOOLEAN),
            ("http_proxy", LogicalType::VARCHAR),
            ("http_proxy_password", LogicalType::VARCHAR),
            ("http_proxy_username", LogicalType::VARCHAR),
            (
                "extra_http_headers",
                LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR),
            ),
            ("bearer_token", LogicalType::VARCHAR),
        ]
    };
    #[allow(unused_mut)]
    let mut functions = vec![
        CreateSecretFunction {
            secret_type: "http",
            provider: "config",
            function: create_http_secret_from_config,
            named_parameters: parameters(),
        },
        CreateSecretFunction {
            secret_type: "http",
            provider: "env",
            function: create_http_secret_from_env,
            named_parameters: parameters(),
        },
    ];
    #[cfg(feature = "httpfs")]
    functions.extend(super::s3_secrets::secret_functions());
    #[cfg(feature = "aws")]
    functions.extend(super::aws_secrets::secret_functions());
    #[cfg(feature = "azure")]
    functions.extend(super::azure_secrets::secret_functions());
    functions
}

/// `TryGetEnv`: the variable, or else its upper-case name.
fn try_get_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .or_else(|| std::env::var(name.to_uppercase()).ok())
}

/// `KeyValueSecret::TrySetValue` of every HTTP option given, then the redacted keys.
fn fill_http_secret(secret: &mut KeyValueSecret, input: &CreateSecretInput) {
    for key in HTTP_OPTIONS {
        if let Some(value) = input.option(key) {
            secret.set(key, value.clone());
        }
    }
    secret.redact_keys = HTTP_REDACTED_KEYS.iter().map(|key| key.to_string()).collect();
}

/// `CreateHTTPSecretFunctions::CreateHTTPSecretFromEnv`: the proxy settings of the environment,
/// which the options given override.
fn create_http_secret_from_env(input: &CreateSecretInput) -> pintaildb_common::Result<KeyValueSecret> {
    let mut secret = KeyValueSecret::new(input.scope.clone(), &input.secret_type, &input.provider, &input.name);
    for key in ["http_proxy", "http_proxy_password", "http_proxy_username"] {
        if let Some(value) = try_get_env(key) {
            secret.set(key, Value::varchar(value));
        }
    }
    fill_http_secret(&mut secret, input);
    Ok(secret)
}

/// `CreateHTTPSecretFunctions::CreateHTTPSecretFromConfig`.
fn create_http_secret_from_config(input: &CreateSecretInput) -> pintaildb_common::Result<KeyValueSecret> {
    let mut secret = KeyValueSecret::new(input.scope.clone(), &input.secret_type, &input.provider, &input.name);
    fill_http_secret(&mut secret, input);
    Ok(secret)
}
