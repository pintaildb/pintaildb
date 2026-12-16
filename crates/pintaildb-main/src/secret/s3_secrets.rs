// Ported from cpp-baseline-httpfs/src/create_secret_functions.cpp (`CreateS3SecretFunctions`, `S3SecretBuilder`) and
// cpp-baseline-httpfs/src/s3/s3_provider.cpp (`S3SecretConfig`), at the commit ../cpp-baseline pins
// (.github/config/extensions/httpfs.cmake) @ rust-port-baseline
//
//! The secret types of httpfs's S3 file system, which is compiled in (feature `httpfs`): `s3`, `r2`, `gcs` and `aws`,
//! each with the `config` provider, whose options become the secret's keys. An R2 secret's `ACCOUNT_ID` names its
//! endpoint. An S3 secret's `SSE_C_KEY` is checked when the secret is made, and redacted. `REFRESH` keeps the options
//! the secret was made with, and `REFRESH_INFO` others, as its `refresh_info`: when S3 refuses the secret's
//! credentials, it is made again from them (`SecretManager::refresh_secret`).

use super::default_secrets::{CreateSecretFunction, CreateSecretInput, SecretType};
use super::key_value::KeyValueSecret;
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;
use pintaildb_common::{Error, ErrorKind, Result};

/// `S3SecretConfig::SecretTypes`.
const TYPES: [&str; 4] = ["s3", "r2", "gcs", "aws"];

/// `RegisterCreateSecretFunction`: the types, with `config` their default provider.
pub fn secret_types() -> Vec<SecretType> {
    TYPES
        .iter()
        .map(|name| SecretType {
            name,
            default_provider: "config",
            extension: "httpfs",
        })
        .collect()
}

/// `SetBaseNamedParams` and `S3SecretConfig::SetSecretNamedParameters`.
fn named_parameters(secret_type: &str) -> Vec<(&'static str, LogicalType)> {
    let mut parameters = vec![
        ("key_id", LogicalType::VARCHAR),
        ("secret", LogicalType::VARCHAR),
        ("region", LogicalType::VARCHAR),
        ("session_token", LogicalType::VARCHAR),
        ("endpoint", LogicalType::VARCHAR),
        ("url_style", LogicalType::VARCHAR),
        ("use_ssl", LogicalType::BOOLEAN),
        ("verify_ssl", LogicalType::BOOLEAN),
        ("kms_key_id", LogicalType::VARCHAR),
        ("url_compatibility_mode", LogicalType::BOOLEAN),
        ("requester_pays", LogicalType::BOOLEAN),
        ("refresh", LogicalType::VARCHAR),
        ("http_proxy", LogicalType::VARCHAR),
        ("http_proxy_password", LogicalType::VARCHAR),
        ("http_proxy_username", LogicalType::VARCHAR),
        (
            "extra_http_headers",
            LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR),
        ),
        (
            "refresh_info",
            LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR),
        ),
    ];
    match secret_type {
        "s3" => parameters.push(("sse_c_key", LogicalType::VARCHAR)),
        "r2" => parameters.push(("account_id", LogicalType::VARCHAR)),
        "gcs" => {
            parameters.push(("bearer_token", LogicalType::VARCHAR));
            parameters.push(("user_project", LogicalType::VARCHAR));
        }
        _ => {}
    }
    parameters
}

/// The `config` provider of each type.
pub fn secret_functions() -> Vec<CreateSecretFunction> {
    TYPES
        .iter()
        .map(|secret_type| CreateSecretFunction {
            secret_type,
            provider: "config",
            function: create_secret_from_config,
            named_parameters: named_parameters(secret_type),
        })
        .collect()
}

/// `S3SecretConfig::DefaultSecretScope`.
fn default_scope(secret_type: &str) -> Vec<String> {
    let scope: &[&str] = match secret_type {
        "s3" => &["s3://", "s3n://", "s3a://"],
        "r2" => &["r2://"],
        "gcs" => &["gcs://", "gs://"],
        _ => &[""],
    };
    scope.iter().map(|prefix| prefix.to_string()).collect()
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

/// `S3SecretBuilder::Create`.
fn create_secret_from_config(input: &CreateSecretInput) -> Result<KeyValueSecret> {
    let scope = if input.scope.is_empty() {
        default_scope(&input.secret_type)
    } else {
        input.scope.clone()
    };
    let mut secret = KeyValueSecret::new(scope, &input.secret_type, &input.provider, &input.name);
    // whether `refresh` or `refresh_info` set the secret's refresh
    let mut refresh = false;
    secret.redact_keys = ["secret", "session_token"].iter().map(|key| key.to_string()).collect();
    // `ApplySecretDefaults`: an R2 account's endpoint, path-style
    if input.secret_type == "r2"
        && let Some((_, account)) = input
            .options
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("account_id"))
    {
        secret.set(
            "endpoint",
            Value::varchar(format!("{}.r2.cloudflarestorage.com", account.try_to_string()?)),
        );
        secret.set("url_style", Value::varchar("path"));
    }
    for (name, value) in &input.options {
        let name = name.to_lowercase();
        match name.as_str() {
            "key_id"
            | "secret"
            | "http_proxy"
            | "http_proxy_password"
            | "http_proxy_username"
            | "extra_http_headers" => secret.set(&name, value.clone()),
            "region" | "session_token" | "endpoint" | "kms_key_id" => {
                secret.set(&name, Value::varchar(value.try_to_string()?));
            }
            "url_style" => {
                let style = value.try_to_string()?.to_lowercase();
                pintaildb_httpfs::s3::auth::parse_url_style(&style)?;
                secret.set(&name, Value::varchar(style));
            }
            "use_ssl" | "verify_ssl" | "url_compatibility_mode" | "requester_pays" => {
                // `SetBooleanOption`
                if *value.logical_type() != LogicalType::BOOLEAN {
                    return Err(invalid(format!(
                        "Invalid type passed to secret option: '{name}', found '{}', expected: 'BOOLEAN'",
                        value.logical_type()
                    )));
                }
                secret.set(&name, value.clone());
            }
            "refresh" => {
                // `SetRefresh`: any value keeps the options, though only `auto` counts against `refresh_info`
                if refresh {
                    return Err(refresh_conflict());
                }
                refresh = value.try_to_string()?.to_lowercase() == "auto";
                secret.set("refresh", Value::varchar("auto"));
                let fields = input
                    .options
                    .iter()
                    .map(|(name, value)| (name.to_lowercase(), value.clone()))
                    .collect();
                if input
                    .options
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case("sse_c_key"))
                {
                    secret.redact_keys.insert("refresh_info".to_string());
                }
                secret.set("refresh_info", Value::struct_value(fields));
            }
            "refresh_info" => {
                // `SetRefreshInfo`
                if refresh {
                    return Err(refresh_conflict());
                }
                refresh = true;
                let fields = map_to_struct(value)?;
                if fields.iter().any(|(name, _)| name.eq_ignore_ascii_case("sse_c_key")) {
                    secret.redact_keys.insert("refresh_info".to_string());
                }
                secret.set("refresh_info", Value::struct_value(fields));
            }
            "sse_c_key" if input.secret_type == "s3" => {
                // `S3SecretConfig::TryApplySecretOption`
                let key = pintaildb_httpfs::s3::auth::SseCustomerKey::create(&value.try_to_string()?)?;
                secret.set(&name, Value::varchar(key.key()));
                secret.redact_keys.insert(name.clone());
            }
            "account_id" if input.secret_type == "r2" => {}
            "bearer_token" if input.secret_type == "gcs" => {
                secret.set(&name, value.clone());
                secret.redact_keys.insert(name.clone());
            }
            "user_project" if input.secret_type == "gcs" => secret.set(&name, value.clone()),
            _ => {
                return Err(invalid(format!(
                    "Unknown named parameter passed to CreateSecretFunctionInternal: {name}"
                )));
            }
        }
    }
    Ok(secret)
}

fn refresh_conflict() -> Error {
    invalid("Can not set `refresh` and `refresh_info` at the same time")
}

/// `MapToStruct`: the entries of the map `map`, by name as given.
fn map_to_struct(map: &Value) -> Result<Vec<(String, Value)>> {
    use pintaildb_common::value::ValueData;
    let ValueData::List(entries) = map.data() else {
        return Err(invalid("Invalid input passed to refresh_info"));
    };
    entries
        .iter()
        .map(|entry| match entry.data() {
            ValueData::Struct(pair) if pair.len() == 2 => Ok((pair[0].try_to_string()?, pair[1].clone())),
            _ => Err(invalid("Invalid input passed to refresh_info")),
        })
        .collect()
}
