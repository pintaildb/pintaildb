// Ported from the C++ baseline's aws extension: src/aws_secret.cpp (`CreateAWSSecretFromCredentialChain`,
// `CreateAWSSecretWithoutCredentials`, `CreateAwsSecretFunctions::Register`) and src/aws_default_secret_storage.cpp
// (`AwsDefaultSecretStorage`), at the commit ../cpp-baseline pins in .github/config/extensions/aws.cmake.
//
//! The secrets of the aws extension, which is compiled in (feature `aws`, crate `pintaildb-aws`): the
//! `credential_chain` provider of the `s3`, `r2`, `gcs`, `aws` and `rds` types, the `none` provider (a secret without
//! credentials, so requests go unsigned), and the `aws_default` storage `LOAD aws` adds: `__aws_default` (type `aws`)
//! and `__aws_default_s3` (type `s3`), listed with provider `lazy` until the first lookup resolves the default
//! credential chain, and losing to any explicit secret that matches.
//!
//! Differences from C++: an `rds` secret with `RDS_TEMPLATE_SECRET_NAME` does not generate its token (the `rds` type
//! belongs to the postgres extension, which PintailDB does not have); no warning is shown when no region is found.

use super::default_secrets::{CreateSecretFunction, CreateSecretInput};
use super::key_value::KeyValueSecret;
use super::{OnConflict, SecretEntry, SecretPersistType, SecretSettings};
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::{Error, ErrorKind, Result};
use std::sync::Arc;

/// `AwsDefaultSecretStorage::STORAGE_NAME`.
pub const STORAGE_NAME: &str = "aws_default";
/// `AwsDefaultSecretStorage::AWS_SECRET_NAME`.
pub const AWS_SECRET_NAME: &str = "__aws_default";
/// `AwsDefaultSecretStorage::S3_SECRET_NAME`.
pub const S3_SECRET_NAME: &str = "__aws_default_s3";
/// `AwsDefaultSecretStorage::TIE_BREAK_OFFSET`: any explicit secret that matches wins.
pub const TIE_BREAK_OFFSET: i64 = 1_000_000_000_000;

/// The types the `credential_chain` provider is registered for.
const TYPES: [&str; 5] = ["s3", "r2", "gcs", "aws", "rds"];

/// The settings the provider and the default storage read, which `SecretSettings::values` carries.
pub const SETTINGS: [&str; 7] = [
    "enable_external_access",
    "s3_region",
    pintaildb_aws::DEFAULT_CREDENTIALS_SETTING,
    "s3_access_key_id",
    "s3_secret_access_key",
    "s3_session_token",
    "s3_endpoint",
];

/// The `named_parameters` of `credential_chain` for a type.
fn named_parameters(secret_type: &str) -> Vec<(&'static str, LogicalType)> {
    let mut parameters = vec![
        ("key_id", LogicalType::VARCHAR),
        ("secret", LogicalType::VARCHAR),
        ("region", LogicalType::VARCHAR),
        ("session_token", LogicalType::VARCHAR),
        ("endpoint", LogicalType::VARCHAR),
        ("url_style", LogicalType::VARCHAR),
        ("use_ssl", LogicalType::BOOLEAN),
        ("url_compatibility_mode", LogicalType::BOOLEAN),
        ("assume_role_arn", LogicalType::VARCHAR),
        ("external_id", LogicalType::VARCHAR),
        ("web_identity_token_file", LogicalType::VARCHAR),
        ("session_name", LogicalType::VARCHAR),
        ("http_proxy", LogicalType::VARCHAR),
        ("http_proxy_username", LogicalType::VARCHAR),
        ("http_proxy_password", LogicalType::VARCHAR),
        ("refresh", LogicalType::VARCHAR),
    ];
    match secret_type {
        "r2" => parameters.push(("account_id", LogicalType::VARCHAR)),
        "rds" => {
            parameters.push(("rds_user", LogicalType::VARCHAR));
            parameters.push(("rds_host", LogicalType::VARCHAR));
            parameters.push(("rds_port", LogicalType::VARCHAR));
            parameters.push(("rds_template_secret_name", LogicalType::VARCHAR));
        }
        _ => {}
    }
    parameters.push(("chain", LogicalType::VARCHAR));
    parameters.push(("profile", LogicalType::VARCHAR));
    parameters.push(("validation", LogicalType::VARCHAR));
    parameters
}

/// `CreateAwsSecretFunctions::Register`: `credential_chain` for each type, and `none` for all but `rds`.
pub fn secret_functions() -> Vec<CreateSecretFunction> {
    let mut functions = Vec::new();
    for secret_type in TYPES {
        functions.push(CreateSecretFunction {
            secret_type,
            provider: "credential_chain",
            function: create_from_credential_chain,
            named_parameters: named_parameters(secret_type),
        });
        if secret_type != "rds" {
            functions.push(CreateSecretFunction {
                secret_type,
                provider: "none",
                function: create_without_credentials,
                named_parameters: Vec::new(),
            });
        }
    }
    functions
}

/// A setting of `SecretSettings::values`.
fn setting<'a>(settings: &'a SecretSettings, name: &str) -> Option<&'a Value> {
    settings
        .values
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
        .filter(|value| !value.is_null())
}

fn setting_flag(settings: &SecretSettings, name: &str, default: bool) -> bool {
    match setting(settings, name).map(Value::data) {
        Some(ValueData::Bool(flag)) => *flag,
        _ => default,
    }
}

/// `TryGetStringParam`.
fn text_option(input: &CreateSecretInput, name: &str) -> Result<String> {
    match input.options.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)) {
        Some((_, value)) if !value.is_null() => value.try_to_string(),
        _ => Ok(String::new()),
    }
}

/// `DefaultScope`.
fn default_scope(secret_type: &str) -> Vec<String> {
    let scope: &[&str] = match secret_type {
        "s3" => &["s3://", "s3n://", "s3a://"],
        "r2" => &["r2://"],
        "gcs" => &["gcs://", "gs://"],
        _ => &[""],
    };
    scope.iter().map(|prefix| prefix.to_string()).collect()
}

/// `ConstructBaseS3Secret`.
fn base_secret(scope: Vec<String>, input: &CreateSecretInput) -> KeyValueSecret {
    let mut secret = KeyValueSecret::new(scope, &input.secret_type, &input.provider, &input.name);
    secret.redact_keys = ["secret", "session_token"].iter().map(|key| key.to_string()).collect();
    secret
}

/// `CreateAWSSecretWithoutCredentials`: the `none` provider.
fn create_without_credentials(input: &CreateSecretInput) -> Result<KeyValueSecret> {
    let scope = if input.scope.is_empty() {
        default_scope(&input.secret_type)
    } else {
        input.scope.clone()
    };
    Ok(base_secret(scope, input))
}

/// The secret `CREATE SECRET (TYPE rds, PROVIDER credential_chain)` makes: the template the postgres extension
/// generates its token from, which holds every option.
fn rds_secret(input: &CreateSecretInput, region: &str) -> Result<KeyValueSecret> {
    let missing = ["rds_user", "rds_host", "rds_port"]
        .iter()
        .map(|name| text_option(input, name))
        .collect::<Result<Vec<_>>>()?
        .iter()
        .any(String::is_empty);
    if missing || region.is_empty() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "Invalid RDS secret parameters, 'RDS_USER', 'RDS_HOST', 'RDS_PORT' and 'REGION' options must be specified",
        ));
    }
    if !text_option(input, "rds_template_secret_name")?.is_empty() {
        return Err(Error::new(
            ErrorKind::NotImplemented,
            "Generating an RDS authentication token is not supported",
        ));
    }
    let mut secret = base_secret(Vec::new(), input);
    for (name, value) in &input.options {
        secret.set(name, value.clone());
    }
    Ok(secret)
}

/// `CreateAWSSecretFromCredentialChain`: the credentials and region `pintaildb-aws` resolves, the options that override
/// them, and the defaults of the type.
fn create_from_credential_chain(input: &CreateSecretInput) -> Result<KeyValueSecret> {
    create_with_environment(input, &pintaildb_aws::Environment::system())
}

/// [`create_from_credential_chain`] with the environment the chain reads.
pub fn create_with_environment(input: &CreateSecretInput, env: &pintaildb_aws::Environment) -> Result<KeyValueSecret> {
    let request = pintaildb_aws::ChainRequest {
        external_access: setting_flag(&input.settings, "enable_external_access", true),
        secret_type: input.secret_type.to_lowercase(),
        profile_given: input
            .options
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("profile")),
        profile: text_option(input, "profile")?,
        assume_role_arn: text_option(input, "assume_role_arn")?,
        external_id: text_option(input, "external_id")?,
        chain: text_option(input, "chain")?,
        web_identity_token_file: text_option(input, "web_identity_token_file")?,
        session_name: text_option(input, "session_name")?,
        validation: text_option(input, "validation")?,
        region: text_option(input, "region")?,
        s3_region_setting: setting(&input.settings, "s3_region")
            .map(Value::try_to_string)
            .transpose()?,
    };
    let resolved = pintaildb_aws::resolve(env, &request)?;
    let secret_type = request.secret_type.as_str();
    if secret_type == "rds" {
        return rds_secret(input, &resolved.region);
    }
    let scope = if input.scope.is_empty() {
        default_scope(secret_type)
    } else {
        input.scope.clone()
    };
    let mut secret = base_secret(scope, input);
    if resolved.region_missing {
        warn(&input.settings, REGION_WARNING)?;
    }
    if !resolved.region.is_empty() {
        secret.set("region", Value::varchar(&resolved.region));
    }
    let mut refresh = text_option(input, "refresh")?;
    // the STS chains refresh unless told otherwise
    if (resolved.chain == "sts" || resolved.chain == "web_identity") && refresh.is_empty() {
        refresh = "auto".to_string();
    }
    if refresh == "auto" {
        let fields = input
            .options
            .iter()
            .map(|(name, value)| (name.to_lowercase(), value.clone()))
            .collect();
        secret.set("refresh_info", Value::struct_value(fields));
    }
    if let Some(credentials) = resolved
        .credentials
        .as_ref()
        .filter(|credentials| !credentials.is_expired())
    {
        secret.set("key_id", Value::varchar(&credentials.access_key_id));
        secret.set("secret", Value::varchar(&credentials.secret_access_key));
        secret.set("session_token", Value::varchar(&credentials.session_token));
        if let Some(expiration) = credentials.expiration_ms {
            secret.set("expiration_epoch_ms", Value::bigint(expiration));
        }
    }
    // `ParseCoreS3Config`: what is given wins over what was found (C++ reads `s3_url_compatibility_mode`, which
    // is not a parameter, so `URL_COMPATIBILITY_MODE` is taken and not kept)
    for name in [
        "key_id",
        "secret",
        "region",
        "endpoint",
        "session_token",
        "url_style",
        "use_ssl",
        "s3_url_compatibility_mode",
        "http_proxy",
        "http_proxy_username",
        "http_proxy_password",
    ] {
        if let Some((_, value)) = input.options.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)) {
            secret.set(name, value.clone());
        }
    }
    let endpoint_empty = secret
        .map
        .get("endpoint")
        .is_none_or(|(_, value)| value.try_to_string().unwrap_or_default().is_empty());
    if endpoint_empty {
        match secret_type {
            "s3" => secret.set("endpoint", Value::varchar("s3.amazonaws.com")),
            "r2" => {
                let account = text_option(input, "account_id")?;
                if input
                    .options
                    .iter()
                    .any(|(key, _)| key.eq_ignore_ascii_case("account_id"))
                {
                    secret.set(
                        "endpoint",
                        Value::varchar(format!("{account}.r2.cloudflarestorage.com")),
                    );
                }
            }
            "gcs" => secret.set("endpoint", Value::varchar("storage.googleapis.com")),
            _ => {}
        }
    }
    let url_style_empty = secret
        .map
        .get("url_style")
        .is_none_or(|(_, value)| value.try_to_string().unwrap_or_default().is_empty());
    if url_style_empty && (secret_type == "gcs" || secret_type == "r2") {
        secret.set("url_style", Value::varchar("path"));
    }
    Ok(secret)
}

/// The input of a secret of the default storage (`DefaultSecretInput`).
fn default_input(secret_type: &str, name: &str, provider: &str, settings: &SecretSettings) -> CreateSecretInput {
    CreateSecretInput {
        secret_type: secret_type.to_string(),
        provider: provider.to_string(),
        name: name.to_string(),
        scope: Vec::new(),
        options: Vec::new(),
        settings: settings.clone(),
    }
}

/// `SecretWithoutCredentials`.
fn without_credentials(secret_type: &str, name: &str, provider: &str) -> KeyValueSecret {
    let mut secret = KeyValueSecret::new(default_scope(secret_type), secret_type, provider, name);
    secret.redact_keys = ["secret", "session_token"].iter().map(|key| key.to_string()).collect();
    secret
}

/// `AwsDefaultSecretStorage`: the secrets the default credential chain resolves to.
#[derive(Debug)]
pub struct DefaultStorage {
    resolved: bool,
    dropped: bool,
    s3: Arc<KeyValueSecret>,
    aws: Arc<KeyValueSecret>,
}

impl Default for DefaultStorage {
    fn default() -> Self {
        Self {
            resolved: false,
            dropped: false,
            s3: Arc::new(without_credentials("s3", S3_SECRET_NAME, "lazy")),
            aws: Arc::new(without_credentials("aws", AWS_SECRET_NAME, "lazy")),
        }
    }
}

impl DefaultStorage {
    /// `MakeEntry`.
    fn entry(secret: &Arc<KeyValueSecret>) -> SecretEntry {
        SecretEntry {
            persist_type: SecretPersistType::Temporary,
            storage_mode: STORAGE_NAME.to_string(),
            secret: secret.clone(),
        }
    }

    /// `SetSecrets`: the S3 secret without its endpoint and URL style, which keep coming from the settings, and the
    /// AWS identity, without what only applies to S3 requests.
    fn set_secrets(&mut self, mut s3: KeyValueSecret) {
        s3.map.remove("endpoint");
        s3.map.remove("url_style");
        let mut aws = KeyValueSecret::new(vec![String::new()], "aws", &s3.provider, AWS_SECRET_NAME);
        aws.redact_keys = s3.redact_keys.clone();
        for (key, entry) in &s3.map {
            if key != "refresh_info" {
                aws.map.insert(key.clone(), entry.clone());
            }
        }
        self.aws = Arc::new(aws);
        self.s3 = Arc::new(s3);
    }

    /// `Resolve`: the credential chain, once; no credentials (or an error) leave a secret without them.
    fn resolve(&mut self, settings: &SecretSettings) {
        self.resolved = true;
        let mut input = default_input("s3", S3_SECRET_NAME, "credential_chain", settings);
        input.options = vec![
            ("validation".to_string(), Value::varchar("none")),
            ("refresh".to_string(), Value::varchar("auto")),
        ];
        if let Ok(secret) = create_from_credential_chain(&input)
            && secret.map.contains_key("key_id")
        {
            self.set_secrets(secret);
            return;
        }
        self.set_secrets(without_credentials("s3", S3_SECRET_NAME, "none"));
    }

    /// `AllSecrets`.
    pub fn all(&self) -> Vec<SecretEntry> {
        if self.dropped {
            return Vec::new();
        }
        vec![Self::entry(&self.aws), Self::entry(&self.s3)]
    }

    /// The secret of the lower-case name (`GetSecretByName`).
    pub fn get(&self, key: &str) -> Option<SecretEntry> {
        if self.dropped {
            return None;
        }
        match key {
            AWS_SECRET_NAME => Some(Self::entry(&self.aws)),
            S3_SECRET_NAME => Some(Self::entry(&self.s3)),
            _ => None,
        }
    }

    /// The secret of a type a lookup may take (`LookupSecret` before `SelectBestMatch`): none when the default
    /// credentials are off, external access is, or (for S3) the `s3_*` settings configure S3.
    pub fn lookup(&mut self, secret_type: &str, settings: &SecretSettings) -> Option<SecretEntry> {
        if secret_type != "s3" && secret_type != "aws" {
            return None;
        }
        if !setting_flag(settings, pintaildb_aws::DEFAULT_CREDENTIALS_SETTING, true)
            || !setting_flag(settings, "enable_external_access", true)
        {
            return None;
        }
        if secret_type == "s3"
            && [
                "s3_access_key_id",
                "s3_secret_access_key",
                "s3_session_token",
                "s3_endpoint",
            ]
            .iter()
            .any(|name| {
                setting(settings, name).is_some_and(|value| !value.try_to_string().unwrap_or_default().is_empty())
            })
        {
            return None;
        }
        if self.dropped {
            return None;
        }
        if !self.resolved {
            self.resolve(settings);
        }
        Some(Self::entry(if secret_type == "s3" { &self.s3 } else { &self.aws }))
    }

    /// `StoreSecret`: only the refresh of the S3 secret, which replaces both.
    pub fn store(&mut self, secret: KeyValueSecret, on_conflict: OnConflict) -> Result<()> {
        if !secret.name.eq_ignore_ascii_case(S3_SECRET_NAME) || on_conflict != OnConflict::Replace {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("Secrets cannot be created in the '{STORAGE_NAME}' secret storage"),
            ));
        }
        self.resolved = true;
        self.dropped = false;
        self.set_secrets(secret);
        Ok(())
    }

    /// `DropSecretByName`: dropping one drops both, for the lifetime of the database.
    pub fn drop_secret(&mut self) {
        self.dropped = true;
    }
}

/// The warning C++ logs when no region is found (`DUCKDB_LOG_WARNING` in `CreateAWSSecretFromCredentialChain`).
const REGION_WARNING: &str = "Set region explicitly using REGION 'us-east-1' in your CREATE SECRET statement, adding a \
     region to your profile in ~/.aws/config or configure the AWS_REGION or AWS_DEFAULT_REGION environment variables.";

/// Logs `message` at level WARNING with the connection's logger, if it logs warnings; with
/// warnings as errors on, the warning is the statement's error, as in C++.
fn warn(settings: &SecretSettings, message: &str) -> Result<()> {
    let Some(target) = settings.log.as_ref() else {
        return Ok(());
    };
    let logger = target.logger.lock().expect("not poisoned").clone();
    let warnings_as_errors = target.warnings_as_errors.load(std::sync::atomic::Ordering::Relaxed);
    logger.log(
        &target.manager,
        "",
        pintaildb_core::logging::LogLevel::Warning,
        message,
        warnings_as_errors,
    )
}
