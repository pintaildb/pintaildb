// Ported from the C++ baseline's aws extension: src/aws_secret.cpp (its custom credentials provider chain,
// `CreateAWSSecretFromCredentialChain`, `ConstructErrorMessage`, `GetAwsProfile`) and src/utils/utils.cpp
// (`ResolveAwsRegion`), at the commit ../cpp-baseline pins in .github/config/extensions/aws.cmake; and the SDK's
// `DefaultAWSCredentialsProviderChain`.
//
//! The `credential_chain` provider without the secret: which credentials and region a `CREATE SECRET` resolves to,
//! and its errors. `pintaildb-database` makes the secret of them (`secret/aws_secrets.rs`).

use crate::profile::{self, Section};
use crate::providers::{AssumeRole, ContainerEndpoint, DEFAULT_CREDS_LOAD_FREQ_SECONDS, Provider, WebIdentity};
use crate::{Credentials, Environment, now_ms};
use pintaildb_common::{Error, ErrorKind, Result};

/// The options of a `CREATE SECRET (PROVIDER credential_chain)` the chain reads, and what of the connection it needs.
#[derive(Debug, Clone, Default)]
pub struct ChainRequest {
    /// `enable_external_access`
    pub external_access: bool,
    /// the secret type, lower case
    pub secret_type: String,
    /// `PROFILE` was given (even empty)
    pub profile_given: bool,
    pub profile: String,
    pub assume_role_arn: String,
    pub external_id: String,
    pub chain: String,
    pub web_identity_token_file: String,
    pub session_name: String,
    pub validation: String,
    /// `REGION`
    pub region: String,
    /// the `s3_region` setting, when httpfs has it
    pub s3_region_setting: Option<String>,
}

/// What the chain resolved to.
#[derive(Debug, Clone, Default)]
pub struct Resolved {
    /// the credentials found; `None` when there are none and `VALIDATION 'none'` allowed that
    pub credentials: Option<Credentials>,
    pub region: String,
    /// the chain used: `CHAIN`, or `config` when the default chain found nothing
    pub chain: String,
    /// the profile, after `AWS_PROFILE` and the default
    pub profile: String,
    /// `REGION` resolved to nothing, the case C++ logs a warning for
    pub region_missing: bool,
}

fn invalid_configuration(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidConfiguration, message)
}

fn invalid_input(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

/// `GetAwsProfile`: the profile of the config file, an error when it has none of that name and `require` holds.
pub fn config_profile(env: &Environment, name: &str, require: bool) -> Result<Section> {
    if let Some(section) = profile::config_file(env).profile(name) {
        return Ok(section.clone());
    }
    if require {
        return Err(invalid_configuration(format!(
            "Secret Validation Failure: no profile '{name}' found in config file {}",
            profile::config_file_path(env)
        )));
    }
    Ok(Section::new())
}

/// `ResolveAwsRegion`: `REGION`, the `s3_region` setting, `AWS_REGION`, `AWS_DEFAULT_REGION`, the profile's region.
pub fn resolve_region(env: &Environment, explicit: &str, setting: Option<&str>, profile: &str) -> String {
    if !explicit.is_empty() {
        return explicit.to_string();
    }
    if let Some(setting) = setting
        && !setting.is_empty()
    {
        return setting.to_string();
    }
    if let Some(region) = env.var("AWS_REGION").or_else(|| env.var("AWS_DEFAULT_REGION")) {
        return region;
    }
    let name = if profile.is_empty() { "default" } else { profile };
    config_profile(env, name, false)
        .ok()
        .and_then(|section| section.get("region").cloned())
        .unwrap_or_default()
}

/// `DefaultAWSCredentialsProviderChain`: the environment, the profile's keys, its `credential_process`, web identity,
/// SSO, and then the container endpoint when the environment names one, else the instance metadata.
pub fn default_chain(env: &Environment) -> Vec<Provider> {
    let name = profile::profile_name(env);
    let mut chain = vec![
        Provider::Environment,
        Provider::Profile(name.clone()),
        Provider::Process(name.clone()),
        Provider::WebIdentity(WebIdentity {
            profile: name.clone(),
            ..WebIdentity::default()
        }),
        Provider::Sso(name),
    ];
    match ContainerEndpoint::from_environment(env) {
        Some(endpoint) => chain.push(Provider::Container(endpoint)),
        None if env.var("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI").is_none()
            && env.var("AWS_CONTAINER_CREDENTIALS_FULL_URI").is_none() =>
        {
            chain.push(Provider::Instance)
        }
        None => {}
    }
    chain
}

/// The options a custom chain is built from (the C++ custom credentials provider chain's constructor).
struct ChainOptions<'a> {
    require_credentials: bool,
    profile: &'a str,
    assume_role_arn: &'a str,
    external_id: &'a str,
    web_identity_token_file: &'a str,
    session_name: &'a str,
    region: &'a str,
}

/// The C++ custom credentials provider chain: the providers `CHAIN` names, in its order. The checks that fail are
/// errors when the chain is built, before any credentials are looked for.
fn custom_chain(env: &Environment, chain: &str, options: &ChainOptions<'_>) -> Result<Vec<Provider>> {
    let mut providers = Vec::new();
    for item in chain.split(';') {
        match item {
            "sts" => {
                if options.assume_role_arn.is_empty() {
                    return Err(invalid_configuration(
                        "Chain value 'STS' is only supported with an ASSUME_ROLE_ARN value. If the selected profile \
                         uses STS, add \"CHAIN 'config'\"",
                    ));
                }
                providers.push(Provider::AssumeRole(AssumeRole {
                    role_arn: options.assume_role_arn.to_string(),
                    external_id: options.external_id.to_string(),
                    profile: options.profile.to_string(),
                    region: options.region.to_string(),
                }));
            }
            "sso" => providers.push(Provider::Sso(options.profile.to_string())),
            "env" => providers.push(Provider::Environment),
            "instance" => providers.push(Provider::Instance),
            "container" => match ContainerEndpoint::from_environment(env) {
                Some(endpoint) => providers.push(Provider::Container(endpoint)),
                None => {
                    return Err(invalid_configuration(
                        "Chain value 'container' requires container credentials to be available: \
                         AWS_CONTAINER_CREDENTIALS_RELATIVE_URI or AWS_CONTAINER_CREDENTIALS_FULL_URI must be set in \
                         the environment (ECS and EKS Pod Identity set these automatically)",
                    ));
                }
            },
            "web_identity" => providers.push(Provider::WebIdentity(WebIdentity {
                role_arn: options.assume_role_arn.to_string(),
                token_file: options.web_identity_token_file.to_string(),
                session_name: options.session_name.to_string(),
                profile: options.profile.to_string(),
                region: options.region.to_string(),
            })),
            "process" => providers.push(Provider::Process(options.profile.to_string())),
            "config" => providers.push(config_provider(env, options)?),
            other => {
                return Err(invalid_input(format!(
                    "Unknown provider found while parsing AWS credential chain string: '{other}'"
                )));
            }
        }
    }
    Ok(providers)
}

/// `AddConfigProvider`: the profile's keys, or AssumeRole when the profile or `ASSUME_ROLE_ARN` names a role.
fn config_provider(env: &Environment, options: &ChainOptions<'_>) -> Result<Provider> {
    let profile = config_profile(env, options.profile, options.require_credentials)?;
    let profile_role = profile.get("role_arn").cloned().unwrap_or_default();
    let profile_external = profile.get("external_id").cloned().unwrap_or_default();
    if !profile_role.is_empty() && !options.assume_role_arn.is_empty() {
        return Err(invalid_input(format!(
            "Ambiguous role arn. Role_arn '{profile_role}' defined in profile '{}'. Role_arn '{}' defined in secret \
             statement",
            options.profile, options.assume_role_arn
        )));
    }
    if !profile_external.is_empty() && !options.external_id.is_empty() {
        return Err(invalid_input(format!(
            "Ambiguous external id. external_id '{profile_external}' defined in profile '{}'. external_id '{}' defined \
             in secret statement",
            options.profile, options.external_id
        )));
    }
    let role_arn = if profile_role.is_empty() {
        options.assume_role_arn.to_string()
    } else {
        profile_role
    };
    let external_id = if profile_external.is_empty() {
        options.external_id.to_string()
    } else {
        profile_external
    };
    if role_arn.is_empty() {
        return Ok(Provider::Profile(options.profile.to_string()));
    }
    Ok(Provider::AssumeRole(AssumeRole {
        role_arn,
        external_id,
        profile: options.profile.to_string(),
        region: options.region.to_string(),
    }))
}

/// `AWSCredentialsProviderChain::GetAWSCredentials`: the first provider's credentials that has some.
fn first_credentials(env: &Environment, providers: &[Provider]) -> Option<Credentials> {
    providers.iter().find_map(|provider| provider.credentials(env))
}

/// `ConstructErrorMessage`.
fn validation_error(request: &ChainRequest, chain: &str, profile: &str) -> Error {
    let generates = matches!(
        chain,
        "sts" | "sso" | "instance" | "container" | "process" | "web_identity"
    ) || !request.assume_role_arn.is_empty();
    let mut message = format!(
        "Secret Validation Failure: during `{}` using the following:\n",
        if generates { "generate" } else { "create" }
    );
    let mut line = |label: &str, value: &str| {
        if !value.is_empty() {
            message += &format!("{label}: '{value}'\n");
        }
    };
    line("Profile", profile);
    line("Credential Chain", chain);
    line("Role-arn", &request.assume_role_arn);
    line("External-id", &request.external_id);
    line("Web Identity Token File", &request.web_identity_token_file);
    line("Session Name", &request.session_name);
    invalid_configuration(message)
}

/// `CreateAWSSecretFromCredentialChain`, up to the secret: the checks of the options, the region and the
/// credentials. For an `rds` secret only the checks and the chain are made: its token is not generated here.
pub fn resolve(env: &Environment, request: &ChainRequest) -> Result<Resolved> {
    if !request.external_access {
        return Err(Error::new(
            ErrorKind::Permission,
            "The credential_chain provider cannot be used when external access is disabled (enable_external_access)",
        ));
    }
    let profile = if request.profile.is_empty() {
        profile::profile_name(env)
    } else {
        request.profile.clone()
    };
    if !request.assume_role_arn.is_empty() && request.chain.is_empty() {
        return Err(invalid_configuration(
            "Must pass CHAIN value when passing ASSUME_ROLE_ARN",
        ));
    }
    let validation = request.validation.to_lowercase();
    let mut require_credentials = true;
    if !validation.is_empty() {
        if validation != "exists" && validation != "none" {
            return Err(invalid_input(format!("Unknown AWS validation mode: `{validation}`")));
        }
        require_credentials = validation != "none";
    }
    let region = resolve_region(env, &request.region, request.s3_region_setting.as_deref(), &profile);
    let options = ChainOptions {
        require_credentials,
        profile: &profile,
        assume_role_arn: &request.assume_role_arn,
        external_id: &request.external_id,
        web_identity_token_file: &request.web_identity_token_file,
        session_name: &request.session_name,
        region: &region,
    };
    let mut resolved = Resolved {
        credentials: None,
        region: region.clone(),
        chain: request.chain.clone(),
        profile: profile.clone(),
        region_missing: region.is_empty(),
    };
    if request.secret_type == "rds" {
        if request.chain.is_empty() {
            return Err(invalid_configuration(
                "Invalid RDS secret parameters, 'CHAIN' option must be specified",
            ));
        }
        custom_chain(env, &request.chain, &options)?;
        resolved.region_missing = false;
        return Ok(resolved);
    }
    let mut credentials = if !request.chain.is_empty() {
        first_credentials(env, &custom_chain(env, &request.chain, &options)?)
    } else if request.profile_given {
        first_credentials(env, &[Provider::Profile(profile.clone())])
    } else {
        first_credentials(env, &default_chain(env))
    };
    if credentials.is_none() && request.chain.is_empty() {
        // a profile that assumes a role: the SDK's default chain does not, so the `config` chain does
        resolved.chain = "config".to_string();
        let options = ChainOptions {
            web_identity_token_file: "",
            session_name: "",
            ..options
        };
        credentials = first_credentials(env, &custom_chain(env, "config", &options)?);
    }
    if credentials.is_none() && require_credentials {
        return Err(validation_error(request, &resolved.chain, &profile));
    }
    if let Some(credentials) = &mut credentials
        && resolved.chain == "sts"
    {
        // C++ cannot read the expiry of AssumeRole's credentials, so it says now + the load frequency
        credentials.expiration_ms = Some(now_ms() + DEFAULT_CREDS_LOAD_FREQ_SECONDS * 1000);
    }
    resolved.credentials = credentials;
    Ok(resolved)
}
