// Ported from what the C++ baseline's aws extension (src/aws_secret.cpp, at the commit ../cpp-baseline pins in
// .github/config/extensions/aws.cmake) uses of the AWS SDK for C++: `EnvironmentAWSCredentialsProvider`,
// `ProfileConfigFileAWSCredentialsProvider`, `ProcessCredentialsProvider`, `SSOCredentialsProvider`,
// `STSAssumeRoleCredentialsProvider`, `STSAssumeRoleWebIdentityCredentialsProvider`,
// `InstanceProfileCredentialsProvider` (IMDSv2) and `GeneralHTTPCredentialsProvider` (container credentials).
//
//! The credential providers. Each gives credentials or nothing: like the SDK's providers, a provider that fails (no
//! file, an endpoint that does not answer, an error from STS) gives nothing, and the chain goes on to the next one.
//!
//! Every endpoint can be pointed elsewhere, which the tests use: `AWS_EC2_METADATA_SERVICE_ENDPOINT` (the instance
//! metadata), `AWS_CONTAINER_CREDENTIALS_FULL_URI` (the container), `AWS_ENDPOINT_URL_STS` / `AWS_ENDPOINT_URL` (STS)
//! and `AWS_ENDPOINT_URL_SSO` / `AWS_ENDPOINT_URL` (the SSO portal).

use crate::profile::{self, Section};
use crate::{Credentials, Environment, http_get, http_post_form, http_put, now_ms, parse_iso8601_ms};
use serde_json::Value as Json;

/// `Aws::Auth::DEFAULT_CREDS_LOAD_FREQ_SECONDS`.
pub const DEFAULT_CREDS_LOAD_FREQ_SECONDS: i64 = 300;

/// The address of the instance metadata service.
const IMDS_ENDPOINT: &str = "http://169.254.169.254";
/// The address of the ECS container credentials, for `AWS_CONTAINER_CREDENTIALS_RELATIVE_URI`.
const ECS_ENDPOINT: &str = "http://169.254.170.2";

/// A provider of the chain.
#[derive(Debug, Clone)]
pub enum Provider {
    /// `env`
    Environment,
    /// `config`: the static keys of a profile
    Profile(String),
    /// `process`: a profile's `credential_process`
    Process(String),
    /// `sso`: a profile's SSO role
    Sso(String),
    /// `sts`, or `config` with a profile that names a role: AssumeRole
    AssumeRole(AssumeRole),
    /// `web_identity`: AssumeRoleWithWebIdentity
    WebIdentity(WebIdentity),
    /// `instance`: IMDSv2
    Instance,
    /// `container`: the endpoint the `AWS_CONTAINER_*` variables name
    Container(ContainerEndpoint),
}

/// What AssumeRole is called with.
#[derive(Debug, Clone, Default)]
pub struct AssumeRole {
    pub role_arn: String,
    pub external_id: String,
    /// the profile whose `source_profile` gives the credentials STS is called with; else the default chain
    pub profile: String,
    /// the region of the STS endpoint; `us-east-1` when empty
    pub region: String,
}

/// What `CREATE SECRET` gives the `web_identity` provider (`stsCredentialsProviderConfig`).
#[derive(Debug, Clone, Default)]
pub struct WebIdentity {
    pub role_arn: String,
    pub token_file: String,
    pub session_name: String,
    pub profile: String,
    pub region: String,
}

/// `GeneralHTTPCredentialsProvider`'s endpoint and token.
#[derive(Debug, Clone)]
pub struct ContainerEndpoint {
    pub uri: String,
    pub token: String,
    pub token_file: String,
}

impl ContainerEndpoint {
    /// `GeneralHTTPCredentialsProvider` of the `AWS_CONTAINER_*` variables, `None` unless it `IsValid`: a relative URI
    /// goes to the ECS address, a full one must be HTTPS or go to a loopback or container-metadata address.
    pub fn from_environment(env: &Environment) -> Option<Self> {
        let token = env.var("AWS_CONTAINER_AUTHORIZATION_TOKEN").unwrap_or_default();
        let token_file = env.var("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE").unwrap_or_default();
        if let Some(relative) = env.var("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI") {
            return Some(Self {
                uri: format!("{ECS_ENDPOINT}{relative}"),
                token,
                token_file,
            });
        }
        let full = env.var("AWS_CONTAINER_CREDENTIALS_FULL_URI")?;
        allowed_full_uri(&full).then_some(Self {
            uri: full,
            token,
            token_file,
        })
    }
}

/// `GeneralHTTPCredentialsProvider::ShouldCreateGeneralHTTPProvider`'s check of a full URI.
fn allowed_full_uri(uri: &str) -> bool {
    if uri.starts_with("https://") {
        return true;
    }
    let Some(rest) = uri.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or_default();
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or_default()
    } else {
        authority.split(':').next().unwrap_or_default()
    };
    host == "localhost"
        || host.starts_with("127.")
        || host == "::1"
        || host == "169.254.170.2"
        || host == "169.254.170.23"
        || host.eq_ignore_ascii_case("fd00:ec2::23")
}

impl Provider {
    /// `GetAWSCredentials` of the provider.
    pub fn credentials(&self, env: &Environment) -> Option<Credentials> {
        match self {
            Self::Environment => environment(env),
            Self::Profile(name) => profile_keys(env, name),
            Self::Process(name) => process(env, name),
            Self::Sso(name) => sso(env, name),
            Self::AssumeRole(request) => assume_role(env, request),
            Self::WebIdentity(request) => web_identity(env, request),
            Self::Instance => instance(env),
            Self::Container(endpoint) => container(env, endpoint),
        }
    }
}

/// Credentials with both keys, or none.
fn complete(credentials: Credentials) -> Option<Credentials> {
    (!credentials.access_key_id.is_empty() && !credentials.secret_access_key.is_empty()).then_some(credentials)
}

/// `EnvironmentAWSCredentialsProvider`.
fn environment(env: &Environment) -> Option<Credentials> {
    complete(Credentials {
        access_key_id: env.var("AWS_ACCESS_KEY_ID").unwrap_or_default(),
        secret_access_key: env.var("AWS_SECRET_ACCESS_KEY").unwrap_or_default(),
        session_token: env.var("AWS_SESSION_TOKEN").unwrap_or_default(),
        expiration_ms: None,
    })
}

/// The static keys of a profile section.
fn section_keys(section: &Section) -> Option<Credentials> {
    let key = |name: &str| section.get(name).cloned().unwrap_or_default();
    complete(Credentials {
        access_key_id: key("aws_access_key_id"),
        secret_access_key: key("aws_secret_access_key"),
        session_token: key("aws_session_token"),
        expiration_ms: None,
    })
}

/// `ProfileConfigFileAWSCredentialsProvider`: the keys of the profile, in the credentials file or the config file.
fn profile_keys(env: &Environment, name: &str) -> Option<Credentials> {
    section_keys(&profile::merged_profile(env, name)?)
}

/// The credentials of a JSON document: `AccessKeyId`, `SecretAccessKey`, `Token` or `SessionToken`, `Expiration`.
fn json_credentials(document: &Json) -> Option<Credentials> {
    let text = |name: &str| {
        document
            .get(name)
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let token = match text("Token") {
        token if token.is_empty() => text("SessionToken"),
        token => token,
    };
    complete(Credentials {
        access_key_id: text("AccessKeyId"),
        secret_access_key: text("SecretAccessKey"),
        session_token: token,
        expiration_ms: document
            .get("Expiration")
            .and_then(Json::as_str)
            .and_then(parse_iso8601_ms),
    })
}

/// `ProcessCredentialsProvider`: the JSON the profile's `credential_process` prints (`Version` 1).
fn process(env: &Environment, name: &str) -> Option<Credentials> {
    let command = profile::merged_profile(env, name)?.get("credential_process")?.clone();
    if command.is_empty() {
        return None;
    }
    let output = std::process::Command::new("sh")
        .arg("-c")
        .arg(&command)
        .envs(env.overrides())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let document: Json = serde_json::from_slice(&output.stdout).ok()?;
    if document.get("Version").and_then(Json::as_i64) != Some(1) {
        return None;
    }
    json_credentials(&document)
}

/// `SSOCredentialsProvider`: the role credentials of the SSO portal, for the access token the AWS CLI cached at
/// `aws sso login` (`~/.aws/sso/cache/<sha1>.json`), of the profile's `sso_session` or else its `sso_start_url`.
fn sso(env: &Environment, name: &str) -> Option<Credentials> {
    let config = profile::config_file(env);
    let profile = config.profile(name)?;
    let account = profile.get("sso_account_id")?;
    let role = profile.get("sso_role_name")?;
    let (cache_key, region) = match profile.get("sso_session") {
        Some(session) => (session.clone(), config.sso_session(session)?.get("sso_region")?.clone()),
        None => (
            profile.get("sso_start_url")?.clone(),
            profile.get("sso_region")?.clone(),
        ),
    };
    use sha1::Digest as _;
    let digest = sha1::Sha1::digest(cache_key.as_bytes());
    let file = format!(
        "{}/.aws/sso/cache/{}.json",
        env.home().trim_end_matches('/'),
        crate::hex(&digest)
    );
    let token: Json = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
    let access_token = token.get("accessToken")?.as_str()?;
    let expires = token
        .get("expiresAt")
        .and_then(Json::as_str)
        .and_then(parse_iso8601_ms)?;
    if expires <= now_ms() {
        return None;
    }
    let endpoint = env
        .var("AWS_ENDPOINT_URL_SSO")
        .or_else(|| env.var("AWS_ENDPOINT_URL"))
        .unwrap_or_else(|| format!("https://portal.sso.{region}.amazonaws.com"));
    let url = format!(
        "{}/federation/credentials?account_id={}&role_name={}",
        endpoint.trim_end_matches('/'),
        crate::url_encode(account),
        crate::url_encode(role)
    );
    let response = http_get(&url, &[("x-amz-sso_bearer_token", access_token)], 5).ok()?;
    if response.0 != 200 {
        return None;
    }
    let document: Json = serde_json::from_slice(&response.1).ok()?;
    let role = document.get("roleCredentials")?;
    let text = |name: &str| role.get(name).and_then(Json::as_str).unwrap_or_default().to_string();
    complete(Credentials {
        access_key_id: text("accessKeyId"),
        secret_access_key: text("secretAccessKey"),
        session_token: text("sessionToken"),
        expiration_ms: role.get("expiration").and_then(Json::as_i64),
    })
}

/// The STS endpoint of a region.
fn sts_endpoint(env: &Environment, region: &str) -> String {
    env.var("AWS_ENDPOINT_URL_STS")
        .or_else(|| env.var("AWS_ENDPOINT_URL"))
        .unwrap_or_else(|| {
            let region = if region.is_empty() { "us-east-1" } else { region };
            format!("https://sts.{region}.amazonaws.com")
        })
}

/// A role session name, as the SDK makes one when none is given.
fn session_name() -> String {
    format!("pintaildb-{}", now_ms())
}

/// The credentials STS answers with (`<Credentials>` of an `AssumeRole*Result`).
fn sts_credentials(body: &[u8]) -> Option<Credentials> {
    let text = String::from_utf8_lossy(body);
    let block = crate::xml_element(&text, "Credentials")?;
    let field = |name: &str| {
        crate::xml_element(block, name)
            .map(crate::xml_unescape)
            .unwrap_or_default()
    };
    complete(Credentials {
        access_key_id: field("AccessKeyId"),
        secret_access_key: field("SecretAccessKey"),
        session_token: field("SessionToken"),
        expiration_ms: parse_iso8601_ms(&field("Expiration")),
    })
}

/// The credentials STS is called with to assume a role: the profile's `source_profile`, else the default chain.
fn source_credentials(env: &Environment, profile_name: &str) -> Option<Credentials> {
    if let Some(source) = profile::merged_profile(env, profile_name).and_then(|p| p.get("source_profile").cloned()) {
        return profile_keys(env, &source);
    }
    crate::chain::default_chain(env)
        .iter()
        .find_map(|provider| provider.credentials(env))
}

/// `STSAssumeRoleCredentialsProvider`: AssumeRole, signed with the source credentials. The session lasts 900 seconds,
/// the least STS grants.
fn assume_role(env: &Environment, request: &AssumeRole) -> Option<Credentials> {
    let source = source_credentials(env, &request.profile)?;
    let mut form = vec![
        ("Action", "AssumeRole".to_string()),
        ("Version", "2011-06-15".to_string()),
        ("RoleArn", request.role_arn.clone()),
        ("RoleSessionName", session_name()),
        ("DurationSeconds", "900".to_string()),
    ];
    if !request.external_id.is_empty() {
        form.push(("ExternalId", request.external_id.clone()));
    }
    let region = if request.region.is_empty() {
        "us-east-1"
    } else {
        &request.region
    };
    let response = http_post_form(&sts_endpoint(env, region), &form, Some((&source, region, "sts")), 5).ok()?;
    if response.0 != 200 {
        return None;
    }
    sts_credentials(&response.1)
}

/// `STSAssumeRoleWebIdentityCredentialsProvider`: AssumeRoleWithWebIdentity (unsigned), with the token of the token
/// file. What `CREATE SECRET` does not give comes from `AWS_ROLE_ARN`, `AWS_WEB_IDENTITY_TOKEN_FILE` and
/// `AWS_ROLE_SESSION_NAME`, or else the profile's `role_arn`, `web_identity_token_file` and `role_session_name`.
fn web_identity(env: &Environment, request: &WebIdentity) -> Option<Credentials> {
    let profile = profile::config_file(env)
        .profile(&request.profile)
        .cloned()
        .unwrap_or_default();
    let pick = |given: &str, variable: &str, key: &str| {
        if !given.is_empty() {
            return given.to_string();
        }
        env.var(variable)
            .or_else(|| profile.get(key).cloned())
            .unwrap_or_default()
    };
    let role_arn = pick(&request.role_arn, "AWS_ROLE_ARN", "role_arn");
    let token_file = pick(
        &request.token_file,
        "AWS_WEB_IDENTITY_TOKEN_FILE",
        "web_identity_token_file",
    );
    let mut name = pick(&request.session_name, "AWS_ROLE_SESSION_NAME", "role_session_name");
    if role_arn.is_empty() || token_file.is_empty() {
        return None;
    }
    if name.is_empty() {
        name = session_name();
    }
    let token = std::fs::read_to_string(&token_file).ok()?;
    let form = vec![
        ("Action", "AssumeRoleWithWebIdentity".to_string()),
        ("Version", "2011-06-15".to_string()),
        ("RoleArn", role_arn),
        ("RoleSessionName", name),
        ("WebIdentityToken", token.trim().to_string()),
    ];
    let response = http_post_form(&sts_endpoint(env, &request.region), &form, None, 5).ok()?;
    if response.0 != 200 {
        return None;
    }
    sts_credentials(&response.1)
}

/// `InstanceProfileCredentialsProvider` (IMDSv2): a session token (PUT `/latest/api/token`), the instance's role
/// (`/latest/meta-data/iam/security-credentials/`) and its credentials. Without a token (an IMDSv1 service) the
/// requests go without one. Off when `AWS_EC2_METADATA_DISABLED` is `true`.
fn instance(env: &Environment) -> Option<Credentials> {
    if env
        .var("AWS_EC2_METADATA_DISABLED")
        .is_some_and(|value| value.eq_ignore_ascii_case("true"))
    {
        return None;
    }
    let endpoint = env
        .var("AWS_EC2_METADATA_SERVICE_ENDPOINT")
        .unwrap_or_else(|| IMDS_ENDPOINT.to_string());
    let endpoint = endpoint.trim_end_matches('/');
    let token = match http_put(
        &format!("{endpoint}/latest/api/token"),
        &[("x-aws-ec2-metadata-token-ttl-seconds", "21600")],
        1,
    ) {
        Ok((200, body)) => String::from_utf8_lossy(&body).trim().to_string(),
        // the service is not there: no credentials, and no second wait
        Err(_) => return None,
        Ok(_) => String::new(),
    };
    let headers: Vec<(&str, &str)> = if token.is_empty() {
        Vec::new()
    } else {
        vec![("x-aws-ec2-metadata-token", token.as_str())]
    };
    let base = format!("{endpoint}/latest/meta-data/iam/security-credentials/");
    let (status, body) = http_get(&base, &headers, 1).ok()?;
    if status != 200 {
        return None;
    }
    let listing = String::from_utf8_lossy(&body);
    let role = listing.lines().map(str::trim).find(|line| !line.is_empty())?;
    let (status, body) = http_get(&format!("{base}{role}"), &headers, 1).ok()?;
    if status != 200 {
        return None;
    }
    json_credentials(&serde_json::from_slice(&body).ok()?)
}

/// `GeneralHTTPCredentialsProvider`: GET of the container endpoint, with the authorization token (or the one in the
/// token file) as `Authorization`.
fn container(_env: &Environment, endpoint: &ContainerEndpoint) -> Option<Credentials> {
    let mut token = endpoint.token.clone();
    if !endpoint.token_file.is_empty() {
        token = std::fs::read_to_string(&endpoint.token_file).ok()?.trim().to_string();
    }
    let headers: Vec<(&str, &str)> = if token.is_empty() {
        Vec::new()
    } else {
        vec![("Authorization", token.as_str())]
    };
    let (status, body) = http_get(&endpoint.uri, &headers, 2).ok()?;
    if status != 200 {
        return None;
    }
    json_credentials(&serde_json::from_slice(&body).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_container_uris() {
        assert!(allowed_full_uri("https://example.com/creds"));
        assert!(allowed_full_uri("http://127.0.0.1:8080/creds"));
        assert!(allowed_full_uri("http://169.254.170.23/v1/credentials"));
        assert!(allowed_full_uri("http://[fd00:ec2::23]/v1/credentials"));
        assert!(!allowed_full_uri("http://example.com/creds"));
        assert!(!allowed_full_uri("ftp://127.0.0.1/"));
    }

    #[test]
    fn sts_answers() {
        let body = b"<AssumeRoleResponse><AssumeRoleResult><Credentials><AccessKeyId>ASIA</AccessKeyId>\
            <SecretAccessKey>s&amp;k</SecretAccessKey><SessionToken>tok</SessionToken>\
            <Expiration>2030-01-02T03:04:05Z</Expiration></Credentials></AssumeRoleResult></AssumeRoleResponse>";
        let credentials = sts_credentials(body).unwrap();
        assert_eq!(credentials.secret_access_key, "s&k");
        assert_eq!(credentials.expiration_ms, Some(1_893_553_445_000));
        assert!(sts_credentials(b"<ErrorResponse><Error><Code>AccessDenied</Code></Error></ErrorResponse>").is_none());
    }
}
