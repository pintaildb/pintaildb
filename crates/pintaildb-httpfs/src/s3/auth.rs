// Ported from cpp-baseline-httpfs/src/s3/s3_auth.cpp, s3_provider.cpp and s3_request.cpp (`S3HeaderBuilder`,
// `S3RequestUtil::CreateHeaders`, `GetError`), and cpp-baseline/src/main/http/http_util.cpp (`CreateSignatureV4`), at the
// commit ../cpp-baseline pins (.github/config/extensions/httpfs.cmake) @ rust-port-baseline
//
//! Who an S3 request is from and where it goes: the provider of a URL's scheme (S3, GCS, R2), the credentials and
//! endpoint read from the best secret for the path and the `s3_*` settings (`S3AuthResolver`), and the headers that
//! sign a request with them (AWS Signature Version 4, or a GCS bearer token).

use super::endpoint::Endpoint;
use pintaildb_common::file_system::{FileOpener, SecretValues};
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::{Error, ErrorKind, Result};

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

/// `S3SSECustomerKey`: an SSE-C key, as sent (base64 of 256 bits), and the base64 MD5 of its bits.
#[derive(Clone, PartialEq, Eq)]
pub struct SseCustomerKey {
    key: String,
    key_md5: String,
}

impl std::fmt::Debug for SseCustomerKey {
    /// The key is not shown, so that no error or log made from these parameters gives it away.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SseCustomerKey")
            .field("key_md5", &self.key_md5)
            .finish_non_exhaustive()
    }
}

impl SseCustomerKey {
    /// `S3SSECustomerKey::Create`: the key of `key`, which must be canonical base64 of 32 bytes. The error does not
    /// repeat it.
    pub fn create(key: &str) -> Result<Self> {
        let error = || invalid("SSE_C_KEY must be a valid base64-encoded 256-bit key");
        let decoded = crate::client::base64_decode(key).ok_or_else(error)?;
        if decoded.len() != 32 || crate::client::base64(&decoded) != key {
            return Err(error());
        }
        use md5::Digest as _;
        Ok(Self {
            key: key.to_string(),
            key_md5: crate::client::base64(&md5::Md5::digest(&decoded)),
        })
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn key_md5(&self) -> &str {
        &self.key_md5
    }
}

/// `S3ProviderType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    S3,
    Gcs,
    R2,
}

/// `ProviderMatches`: the URL schemes of the S3 file system, and the provider each is.
pub const SCHEMES: [(&str, Provider); 6] = [
    ("s3://", Provider::S3),
    ("s3a://", Provider::S3),
    ("s3n://", Provider::S3),
    ("gcs://", Provider::Gcs),
    ("gs://", Provider::Gcs),
    ("r2://", Provider::R2),
];

/// `S3SecretConfig::SecretTypes`: the secret types a path looks for, the first that has one for it winning.
pub const SECRET_TYPES: [&str; 4] = ["s3", "r2", "gcs", "aws"];

/// `S3ProviderMatch`: the provider of a URL, and the scheme it was matched by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub provider: Provider,
    /// the scheme, lower case, as `s3://`
    pub prefix: String,
    /// `IsAlias`: the scheme is one of `s3_url_scheme_aliases`, served as plain S3
    pub alias: bool,
}

/// `S3UrlScheme::TryMatch`: the built-in schemes.
pub fn match_scheme(url: &str) -> Option<Route> {
    let lower = url.get(..6).unwrap_or(url).to_ascii_lowercase();
    SCHEMES
        .iter()
        .find(|(prefix, _)| lower.starts_with(prefix))
        .map(|(prefix, provider)| Route {
            provider: *provider,
            prefix: prefix.to_string(),
            alias: false,
        })
}

/// `S3UrlScheme::TryMatch` with `alias_prefixes` (from [`alias_prefixes`]): the built-in schemes, then the aliases,
/// which plain S3 serves.
pub fn match_scheme_with_aliases(url: &str, alias_prefixes: &[String]) -> Option<Route> {
    if let Some(route) = match_scheme(url) {
        return Some(route);
    }
    let lower = url.to_ascii_lowercase();
    alias_prefixes
        .iter()
        .find(|prefix| lower.starts_with(prefix.as_str()))
        .map(|prefix| Route {
            provider: Provider::S3,
            prefix: prefix.clone(),
            alias: true,
        })
}

/// `S3UrlScheme::MatchRoutedUrl`: the route of a URL the S3 file system took, so a scheme that is not built in is an
/// alias.
fn match_routed_url(url: &str) -> Result<Route> {
    if let Some(route) = match_scheme(url) {
        return Ok(route);
    }
    let Some(scheme_end) = url.find("://") else {
        let prefixes: Vec<&str> = SCHEMES.iter().map(|(prefix, _)| *prefix).collect();
        return Err(Error::new(
            ErrorKind::Io,
            format!(
                "URL needs to start with {} (or a scheme listed in the 's3_url_scheme_aliases' setting)",
                prefixes.join(", ")
            ),
        ));
    };
    Ok(Route {
        provider: Provider::S3,
        prefix: url[..scheme_end + 3].to_ascii_lowercase(),
        alias: true,
    })
}

/// `EXTENSION_FILE_PREFIXES` of the C++ baseline: the schemes another file system (or extension) serves.
const EXTENSION_FILE_PREFIXES: [&str; 12] = [
    "http://", "https://", "s3://", "s3a://", "s3n://", "gcs://", "gs://", "r2://", "azure://", "az://", "abfss://",
    "hf://",
];

/// `SchemeIsReserved`: a scheme an alias may not take, as its own file system serves it.
fn scheme_is_reserved(scheme: &str) -> bool {
    let prefix = format!("{scheme}://");
    SCHEMES.iter().any(|(builtin, _)| *builtin == prefix)
        || EXTENSION_FILE_PREFIXES.contains(&prefix.as_str())
        // the local file system's, and the `abfs` the azure file system serves beside `abfss`
        || scheme == "file"
        || scheme == "abfs"
}

/// `SchemeSyntaxIsValid`: RFC 3986's `ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )`.
fn scheme_syntax_is_valid(scheme: &str) -> bool {
    let mut bytes = scheme.bytes();
    bytes.next().is_some_and(|first| first.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// `S3UrlScheme::NormalizeAliases`, what `SET s3_url_scheme_aliases` stores: the schemes lower case, trimmed and
/// without repeats, each checked.
pub fn normalize_aliases(aliases: &Value) -> Result<Value> {
    let mut normalized: Vec<String> = Vec::new();
    if let ValueData::List(elements) = aliases.data() {
        for element in elements {
            if element.is_null() {
                return Err(invalid("s3_url_scheme_aliases does not accept NULL elements"));
            }
            let text = element.try_to_string()?;
            let alias = text.to_lowercase().trim().to_string();
            if !scheme_syntax_is_valid(&alias) {
                return Err(invalid(format!(
                    "Invalid URL scheme alias '{text}': provide bare scheme names such as 'oss'"
                )));
            }
            if scheme_is_reserved(&alias) {
                return Err(invalid(format!(
                    "Scheme '{alias}' is already handled by a built-in filesystem and cannot be added to \
                     's3_url_scheme_aliases'"
                )));
            }
            if !normalized.contains(&alias) {
                normalized.push(alias);
            }
        }
    }
    Value::list(
        LogicalType::VARCHAR,
        normalized.into_iter().map(Value::varchar).collect(),
    )
}

/// `S3UrlScheme::GetAliasPrefixes`: the prefixes (`oss://`) of the aliases `s3_url_scheme_aliases` holds. A value
/// that was not normalised is filtered, not trusted: a reserved scheme would take the file system that serves it.
pub fn alias_prefixes(aliases: Option<&Value>) -> Vec<String> {
    let Some(ValueData::List(elements)) = aliases.map(Value::data) else {
        return Vec::new();
    };
    elements
        .iter()
        .filter(|element| !element.is_null())
        .filter_map(|element| element.try_to_string().ok())
        .map(|alias| alias.to_lowercase())
        .filter(|alias| scheme_syntax_is_valid(alias) && !scheme_is_reserved(alias))
        .map(|alias| alias + "://")
        .collect()
}

/// `S3URLStyle`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlStyle {
    VirtualHosted,
    Path,
}

/// `S3AuthURLParams::ParseStyle`.
pub fn parse_url_style(style: &str) -> Result<UrlStyle> {
    match style {
        "" | "vhost" | "virtual" => Ok(UrlStyle::VirtualHosted),
        "path" => Ok(UrlStyle::Path),
        _ => Err(invalid(format!(
            "Invalid S3 URL style '{style}': expected 'vhost', 'virtual', 'path', or an empty string"
        ))),
    }
}

/// `AWSEnvironmentCredentialsProvider`: the environment variables C++ copies into the settings when httpfs loads;
/// the later of two for one setting wins.
pub const ENVIRONMENT: [(&str, &str); 9] = [
    ("s3_region", "AWS_DEFAULT_REGION"),
    ("s3_region", "AWS_REGION"),
    ("s3_access_key_id", "AWS_ACCESS_KEY_ID"),
    ("s3_secret_access_key", "AWS_SECRET_ACCESS_KEY"),
    ("s3_session_token", "AWS_SESSION_TOKEN"),
    ("s3_endpoint", "PINTAILDB_S3_ENDPOINT"),
    ("s3_use_ssl", "PINTAILDB_S3_USE_SSL"),
    ("s3_kms_key_id", "PINTAILDB_S3_KMS_KEY_ID"),
    ("s3_requester_pays", "PINTAILDB_S3_REQUESTER_PAYS"),
];

/// `AWSEnvironmentCredentialsProvider::SetExtensionOptionValue` of `setting`: its value from the environment, if any.
pub fn environment_value(setting: &str) -> Option<String> {
    ENVIRONMENT
        .iter()
        .rev()
        .filter(|(name, _)| *name == setting)
        .find_map(|(_, variable)| std::env::var(variable).ok())
}

/// `S3KeyValueReader`: a secret's keys, falling back to the client's settings, then to what the environment says
/// (the value C++ gives the setting when httpfs loads).
struct Reader<'a> {
    secret: Option<SecretValues>,
    opener: &'a dyn FileOpener,
}

impl Reader<'_> {
    fn secret_key(&self, key: &str) -> Option<Value> {
        let secret = self.secret.as_ref()?;
        secret
            .values
            .iter()
            .find(|(name, value)| name.eq_ignore_ascii_case(key) && !value.is_null())
            .map(|(_, value)| value.clone())
    }

    fn setting(&self, name: &str) -> Option<Value> {
        match self.opener.setting(name) {
            Some(value) if !value.is_null() => Some(value),
            _ => environment_value(name).map(|text| match text.to_lowercase().as_str() {
                "true" => Value::boolean(true),
                "false" => Value::boolean(false),
                _ => Value::varchar(text),
            }),
        }
    }

    /// `TryGetSecretKeyOrSetting`: the value, and whether the secret gave it.
    fn get(&self, key: &str, setting: &str) -> Option<(Value, bool)> {
        if let Some(value) = self.secret_key(key) {
            return Some((value, true));
        }
        self.setting(setting).map(|value| (value, false))
    }

    fn text(&self, key: &str, setting: &str, target: &mut String) -> Option<bool> {
        let (value, from_secret) = self.get(key, setting)?;
        *target = value.try_to_string().unwrap_or_default();
        Some(from_secret)
    }

    fn flag(&self, key: &str, setting: &str, target: &mut bool) {
        if let Some((value, _)) = self.get(key, setting) {
            *target = value
                .try_to_string()
                .is_ok_and(|text| text.eq_ignore_ascii_case("true"));
        }
    }
}

/// `S3AuthConfig`: what the secret and settings say, before the endpoint and region are worked out.
#[derive(Debug, Clone)]
struct Config {
    route: Route,
    region: String,
    access_key_id: String,
    secret_access_key: String,
    session_token: String,
    bearer_token: String,
    endpoint: String,
    endpoint_explicit: bool,
    url_style: String,
    use_ssl: bool,
    use_global_endpoint: bool,
    compatibility_mode: bool,
    requester_pays: bool,
    user_project: String,
    kms_key_id: String,
    /// the secret's `sse_c_key`, or the URL's `s3_sse_c_key` (`None` for none)
    sse_c_key: Option<String>,
    /// `s3_enable_deprecated_url_parameters`, set to true
    url_parameters: bool,
}

/// `S3AuthParams`: the provider, the credentials, where requests go and how URLs are addressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthParams {
    pub route: Route,
    /// the R2 profile: an `r2://` URL, or an R2 endpoint (`S3CompatibilityProfile`)
    pub r2_profile: bool,
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: String,
    pub bearer_token: String,
    pub endpoint: Endpoint,
    pub endpoint_explicit: bool,
    pub style: UrlStyle,
    /// `s3_url_compatibility_mode`: globs and `?` are part of the key
    pub compatibility_mode: bool,
    pub requester_pays: bool,
    pub user_project: String,
    /// `s3_kms_key_id`: uploads are encrypted with this KMS key (`x-amz-server-side-encryption`)
    pub kms_key_id: String,
    /// `sse_c_key` (a secret's only, there is no setting): objects are encrypted and read with this key (SSE-C)
    pub sse_customer_key: Option<SseCustomerKey>,
    /// `ParseURLParameters`: the query of a URL holds parameters, not part of the key
    /// (`s3_enable_deprecated_url_parameters`, and not `s3_url_compatibility_mode`)
    pub url_parameters: bool,
}

/// `S3Settings::LegacyURLBehaviorHint`: what an error of a URL with a `?` adds while URL parameters are off.
pub fn legacy_url_hint() -> &'static str {
    "\nS3 URL parameters are disabled by default: '?' and the following text are part of the object key. If this \
     workflow requires legacy behavior, opt in with SET s3_enable_deprecated_url_parameters = true. URL \
     compatibility mode must also be disabled to interpret URL parameters. The setting cannot be re-enabled in this \
     database instance after it has been explicitly set to false."
}

/// `S3Url::ReadQueryParams`: what the parameters of `query` say over the secret and the settings.
fn read_query_parameters(query: &str, config: &mut Config) -> Result<()> {
    if query.is_empty() {
        return Ok(());
    }
    let mut parameters = super::url::parse_query_parameters(query)?;
    let mut take = |name: &str| parameters.remove(name);
    let flag = |name: &str, value: String| match value.as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(Error::new(
            ErrorKind::Io,
            format!("Incorrect setting found for {name}, allowed values are: 'true' or 'false'"),
        )),
    };
    if let Some(region) = take("s3_region") {
        config.region = region;
    }
    if let Some(key) = take("s3_access_key_id") {
        config.access_key_id = key;
    }
    if let Some(secret) = take("s3_secret_access_key") {
        config.secret_access_key = secret;
    }
    if let Some(token) = take("s3_session_token") {
        config.session_token = token;
    }
    if let Some(use_ssl) = take("s3_use_ssl") {
        config.use_ssl = flag("s3_use_ssl", use_ssl)?;
    }
    if let Some(endpoint) = take("s3_endpoint") {
        config.set_endpoint(endpoint);
    }
    if let Some(style) = take("s3_url_style") {
        config.url_style = style;
    }
    if let Some(requester_pays) = take("s3_requester_pays") {
        config.requester_pays = flag("s3_requester_pays", requester_pays)?;
    }
    if let Some(key) = take("s3_sse_c_key") {
        if key.is_empty() {
            // an empty key clears a secret's
            config.sse_c_key = None;
        } else {
            // a `+` of base64 is a space once decoded, unless it was written `%2B`; a key has no spaces
            let key = key.replace(' ', "+");
            SseCustomerKey::create(&key).map_err(|_| {
                Error::new(
                    ErrorKind::Io,
                    "Incorrect setting found for s3_sse_c_key, expected a base64-encoded 256-bit key \
                     (percent-encode '+' as %2B, '/' as %2F and '=' as %3D)",
                )
            })?;
            config.sse_c_key = Some(key);
        }
    }
    let gcs = config.route.provider == Provider::Gcs;
    if gcs && let Some(project) = take("gcs_user_project") {
        config.user_project = project;
    }
    // the version is checked here, and taken by `S3Url::Parse`
    super::version::parse_object_version(config.route.provider, &mut parameters)?;
    if !parameters.is_empty() {
        let mut supported = String::from(
            "'s3_region', 's3_access_key_id', 's3_secret_access_key', 's3_session_token',\n's3_endpoint', \
             's3_url_style', 's3_use_ssl', 's3_requester_pays', 's3_sse_c_key', 's3_version_id'",
        );
        if gcs {
            supported += ", 'gcs_user_project', 'gcs_generation'";
        }
        return Err(Error::new(
            ErrorKind::Io,
            format!("Invalid query parameters found. Supported parameters are:\n{supported}"),
        ));
    }
    Ok(())
}

/// Refuses the parameters of `query` that are keys, for a client that may not give any.
fn refuse_query_credentials(query: &str) -> Result<()> {
    let parameters = super::url::parse_query_parameters(query)?;
    for name in [
        "s3_access_key_id",
        "s3_secret_access_key",
        "s3_session_token",
        "s3_sse_c_key",
    ] {
        if parameters.contains_key(name) {
            return Err(pintaildb_common::file_system::credentials_refused(&format!(
                "{name} in a URL"
            )));
        }
    }
    Ok(())
}

/// `EndpointIsAWS`.
fn endpoint_is_aws(endpoint: &Endpoint) -> bool {
    endpoint.is_empty() || (endpoint.host().starts_with("s3.") && endpoint.host().ends_with(".amazonaws.com"))
}

/// `EndpointIsR2`.
fn endpoint_is_r2(endpoint: &Endpoint) -> bool {
    let Some(prefix) = endpoint.host().strip_suffix(".r2.cloudflarestorage.com") else {
        return false;
    };
    match prefix.split_once('.') {
        _ if prefix.is_empty() || prefix.starts_with('.') => false,
        None => true,
        Some((_, jurisdiction)) => matches!(jurisdiction, "eu" | "us" | "fedramp"),
    }
}

impl AuthParams {
    /// `S3AuthResolver::Resolve` of a path: the best secret of [`SECRET_TYPES`] for it, the settings, the environment.
    pub fn resolve(path: &str, opener: &dyn FileOpener) -> Result<Self> {
        Self::resolve_with_secret(path, None, opener)
    }

    /// [`AuthParams::resolve`] with `secret` in place of the opener's, if given (the secret a refresh made).
    pub fn resolve_with_secret(path: &str, secret: Option<SecretValues>, opener: &dyn FileOpener) -> Result<Self> {
        let route = match_routed_url(path)?;
        let secret = match secret {
            Some(secret) => Some(secret),
            None => opener.secret(path, &SECRET_TYPES)?,
        };
        let reader = Reader { secret, opener };
        let mut config = Self::read_config(route, &reader);
        // `ApplyAuthQueryParameters`
        config.url_parameters = opener
            .setting("s3_enable_deprecated_url_parameters")
            .and_then(|value| value.try_to_string().ok())
            .is_some_and(|value| value == "true");
        if config.url_parameters
            && !config.compatibility_mode
            && let Some((_, query)) = path.split_once('?')
        {
            if !opener.takes_credentials() {
                refuse_query_credentials(query)?;
            }
            read_query_parameters(query, &mut config)?;
        }
        // `GetLegacyURLParameterHint`: what an error says of a `?` in a URL whose parameters are not read
        let hint = if !config.url_parameters && !config.compatibility_mode && path.contains('?') {
            legacy_url_hint()
        } else {
            ""
        };
        Self::finish(config, hint)
    }

    /// `S3AuthResolver::ReadConfig`.
    fn read_config(route: Route, reader: &Reader<'_>) -> Config {
        let mut config = Config {
            route,
            region: String::new(),
            access_key_id: String::new(),
            secret_access_key: String::new(),
            session_token: String::new(),
            bearer_token: String::new(),
            endpoint: String::new(),
            endpoint_explicit: false,
            url_style: String::new(),
            use_ssl: true,
            use_global_endpoint: false,
            compatibility_mode: false,
            requester_pays: false,
            user_project: String::new(),
            kms_key_id: String::new(),
            sse_c_key: None,
            url_parameters: false,
        };
        reader.text("region", "s3_region", &mut config.region);
        reader.text("key_id", "s3_access_key_id", &mut config.access_key_id);
        reader.text("secret", "s3_secret_access_key", &mut config.secret_access_key);
        reader.text("session_token", "s3_session_token", &mut config.session_token);
        reader.text("kms_key_id", "s3_kms_key_id", &mut config.kms_key_id);
        config.sse_c_key = reader.secret_key("sse_c_key").and_then(|key| key.try_to_string().ok());
        reader.flag("use_ssl", "s3_use_ssl", &mut config.use_ssl);
        reader.flag(
            "s3_use_global_endpoint",
            "s3_use_global_endpoint",
            &mut config.use_global_endpoint,
        );
        // `TryGetSecretKeysOrSetting`: the secret's key, its legacy name, then the setting
        if let Some(value) = reader
            .secret_key("url_compatibility_mode")
            .or_else(|| reader.secret_key("s3_url_compatibility_mode"))
        {
            config.compatibility_mode = value
                .try_to_string()
                .is_ok_and(|text| text.eq_ignore_ascii_case("true"));
        } else {
            reader.flag("", "s3_url_compatibility_mode", &mut config.compatibility_mode);
        }
        reader.flag("requester_pays", "s3_requester_pays", &mut config.requester_pays);
        let mut endpoint = String::new();
        let endpoint_from_secret = reader.text("endpoint", "s3_endpoint", &mut endpoint);
        let style_from_secret = reader.text("url_style", "s3_url_style", &mut config.url_style);
        if config.route.provider == Provider::Gcs {
            // GCS takes an endpoint and a URL style from its secret only
            if endpoint_from_secret == Some(true) {
                config.set_endpoint(endpoint);
            }
            if config.url_style.is_empty() || style_from_secret != Some(true) {
                config.url_style = "path".into();
            }
            reader.text("user_project", "gcs_user_project", &mut config.user_project);
            if let Some(token) = reader.secret_key("bearer_token") {
                config.bearer_token = token.try_to_string().unwrap_or_default();
            }
        } else {
            config.set_endpoint(endpoint);
        }
        config
    }

    /// The resolving half of `S3AuthResolver::Resolve`: the GCS defaults, the R2 endpoint, and for AWS the region's
    /// endpoint.
    fn finish(mut config: Config, hint: &str) -> Result<Self> {
        if config.route.provider == Provider::Gcs {
            if config.endpoint.trim().is_empty() {
                config.endpoint = "storage.googleapis.com".into();
                config.endpoint_explicit = false;
            }
            if config.url_style.is_empty() {
                config.url_style = "path".into();
            }
            if config.region.is_empty()
                && config.bearer_token.is_empty()
                && (!config.secret_access_key.is_empty() || !config.access_key_id.is_empty())
            {
                config.region = "auto".into();
            }
        }
        let style = parse_url_style(&config.url_style)?;
        if config.route.provider == Provider::Gcs && config.requester_pays && config.user_project.is_empty() {
            return Err(invalid(format!(
                "GCS Requester Pays requires a billing project; set USER_PROJECT in the GCS secret, or set \
                 gcs_user_project.{hint}"
            )));
        }
        // an aliased scheme is not AWS: no endpoint is an error, not `s3.amazonaws.com`
        if (config.route.alias || config.route.provider == Provider::R2) && config.endpoint.trim().is_empty() {
            let message = if config.route.provider == Provider::R2 {
                format!("R2 requires an endpoint; set ACCOUNT_ID or ENDPOINT in the R2 secret{hint}")
            } else {
                format!(
                    "An aliased URL scheme requires an endpoint; provide ENDPOINT in the secret, set s3_endpoint{hint}"
                )
            };
            return Err(Error::new(ErrorKind::Io, message));
        }
        let mut endpoint = Endpoint::parse(&config.endpoint, config.use_ssl)?;
        if config.route.provider == Provider::S3
            && !config.route.alias
            && endpoint.host() == "s3.amazonaws.com"
            && endpoint.base_path().is_empty()
            && endpoint.is_default_port()
        {
            config.endpoint_explicit = false;
        }
        if config.route.provider == Provider::S3 && (!config.endpoint_explicit || endpoint_is_aws(&endpoint)) {
            let mut region_defaulted = false;
            if config.region.is_empty() {
                if config.access_key_id.is_empty() {
                    if !config.endpoint_explicit {
                        endpoint.set_host("s3.amazonaws.com")?;
                    }
                } else {
                    config.region = "us-east-1".into();
                    region_defaulted = true;
                }
            }
            if !config.endpoint_explicit && !config.region.is_empty() {
                // the global endpoint routes a request of a bucket of unknown region to the bucket's region
                if region_defaulted && config.use_global_endpoint && style == UrlStyle::VirtualHosted {
                    endpoint.set_host("s3.amazonaws.com")?;
                } else {
                    endpoint.set_host(&format!("s3.{}.amazonaws.com", config.region))?;
                }
            }
        }
        let sse_customer_key = config.sse_c_key.as_deref().map(SseCustomerKey::create).transpose()?;
        let r2_profile = config.route.provider == Provider::R2 || endpoint_is_r2(&endpoint);
        if sse_customer_key.is_some() {
            if !config.kms_key_id.is_empty() {
                return Err(invalid("SSE_C_KEY and KMS_KEY_ID cannot be configured together"));
            }
            // `SupportsSSECustomerKey`: the S3 profile, not GCS's or R2's
            if config.route.provider == Provider::Gcs || r2_profile {
                return Err(invalid("SSE_C_KEY is only supported for S3-compatible endpoints"));
            }
            if !endpoint.uses_ssl() {
                return Err(invalid("SSE_C_KEY requires an HTTPS endpoint"));
            }
            if config.access_key_id.is_empty() || config.secret_access_key.is_empty() {
                return Err(invalid(
                    "SSE_C_KEY requires both KEY_ID and SECRET for signed S3 requests",
                ));
            }
        }
        Ok(Self {
            r2_profile,
            route: config.route,
            region: config.region,
            access_key_id: config.access_key_id,
            secret_access_key: config.secret_access_key,
            session_token: config.session_token,
            bearer_token: config.bearer_token,
            endpoint,
            endpoint_explicit: config.endpoint_explicit,
            style,
            compatibility_mode: config.compatibility_mode,
            requester_pays: config.requester_pays,
            user_project: config.user_project,
            kms_key_id: config.kms_key_id,
            sse_customer_key,
            url_parameters: config.url_parameters && !config.compatibility_mode,
        })
    }

    /// `S3AuthParams::WithRegion`: the region S3 named, and for AWS its endpoint.
    pub fn with_region(&self, region: &str) -> Result<Self> {
        let mut result = self.clone();
        result.region = region.to_string();
        if result.route.provider == Provider::S3 && !result.endpoint_explicit {
            result.endpoint.set_host(&format!("s3.{region}.amazonaws.com"))?;
        }
        result.r2_profile = result.route.provider == Provider::R2 || endpoint_is_r2(&result.endpoint);
        Ok(result)
    }

    /// Whether requests carry a GCS bearer token, not an HMAC signature (`S3AuthType::BEARER`).
    pub(crate) fn is_bearer(&self) -> bool {
        self.auth_type() == AuthType::Bearer
    }

    /// Whether requests carry a signature or a token.
    pub(crate) fn sends_credentials(&self) -> bool {
        self.auth_type() != AuthType::Anonymous
    }

    /// `S3Provider::GetAuthType`.
    fn auth_type(&self) -> AuthType {
        if self.route.provider == Provider::Gcs && !self.bearer_token.is_empty() {
            AuthType::Bearer
        } else if self.secret_access_key.is_empty() && self.access_key_id.is_empty() {
            AuthType::Anonymous
        } else {
            AuthType::SigV4
        }
    }

    /// `S3Provider::GetBadRequestError`.
    pub fn bad_request_error(&self) -> String {
        if self.route.provider != Provider::S3 {
            return String::new();
        }
        let mut text = "\n\nBad Request - this can be caused by the S3 region being set incorrectly.".to_string();
        if self.region.is_empty() {
            text += "\n* No region is provided.";
        } else {
            text += &format!("\n* Provided region is: \"{}\"", self.region);
        }
        text
    }

    /// `S3Provider::GetAuthError`.
    pub fn auth_error(&self) -> String {
        let no_keys = self.secret_access_key.is_empty() && self.access_key_id.is_empty();
        match self.route.provider {
            Provider::Gcs => {
                let mut text = "\n\nAuthentication Failure - GCS authentication failed.".to_string();
                if self.bearer_token.is_empty() && no_keys {
                    text += "\n* No credentials provided.";
                    text += "\n* For OAuth2: CREATE SECRET (TYPE GCS, bearer_token 'your-token')";
                    text += "\n* For HMAC: CREATE SECRET (TYPE GCS, key_id 'key', secret 'secret')";
                } else if !self.bearer_token.is_empty() {
                    text += "\n* Bearer token was provided but authentication failed.";
                    text += "\n* Ensure your OAuth2 token is valid and not expired.";
                } else {
                    text += "\n* HMAC credentials were provided but authentication failed.";
                    text += "\n* Ensure your HMAC key_id and secret are correct.";
                }
                text
            }
            Provider::R2 => {
                let mut text = "\n\nAuthentication Failure - R2 authentication failed.".to_string();
                if no_keys {
                    text += "\n* No credentials are provided.";
                    text += "\n* Create an R2 secret with account_id, key_id, and secret.";
                } else {
                    text += "\n* Credentials were provided, but they did not work.";
                }
                text
            }
            Provider::S3 => {
                let mut text = "\n\nAuthentication Failure - this is usually caused by invalid or missing credentials."
                    .to_string();
                if no_keys {
                    text += "\n* No credentials are provided.";
                } else {
                    text += "\n* Credentials are provided, but they did not work.";
                }
                text + "\n* See https://duckdb.org/docs/stable/extensions/httpfs/s3api.html"
            }
        }
    }
}

impl Config {
    /// `SetEndpoint`: explicit unless it is blank.
    fn set_endpoint(&mut self, endpoint: String) {
        self.endpoint_explicit = !endpoint.trim().is_empty();
        self.endpoint = endpoint;
    }
}

/// `S3AuthType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthType {
    Anonymous,
    SigV4,
    Bearer,
}

/// The SHA-256 of nothing, the payload hash of a request without a body.
pub const EMPTY_PAYLOAD_HASH: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    ring::hmac::sign(&key, data.as_bytes()).as_ref().to_vec()
}

/// `HTTPUtil::CreateSignatureV4`.
fn signature_v4(params: &AuthParams, canonical_request: &str, scope: &str, date: &str, datetime: &str) -> String {
    let hash = ring::digest::digest(&ring::digest::SHA256, canonical_request.as_bytes());
    let string_to_sign = format!("AWS4-HMAC-SHA256\n{datetime}\n{scope}\n{}", hex(hash.as_ref()));
    let k_date = hmac(format!("AWS4{}", params.secret_access_key).as_bytes(), date);
    let k_region = hmac(&k_date, &params.region);
    let k_service = hmac(&k_region, "s3");
    let signing_key = hmac(&k_service, "aws4_request");
    hex(&hmac(&signing_key, &string_to_sign))
}

/// The UTC date and time of now, as SigV4 writes them (`%Y%m%d`, `%Y%m%dT%H%M%SZ`).
pub fn now_stamps() -> (String, String) {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64);
    let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    // days since 1970-01-01 to a civil date (Howard Hinnant's `civil_from_days`)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let date = format!("{year:04}{month:02}{day:02}");
    let time = format!("{:02}{:02}{:02}", rest / 3600, rest / 60 % 60, rest % 60);
    (date.clone(), format!("{date}T{time}Z"))
}

/// A request to sign: what `S3RequestUtil::CreateHeaders` is given.
pub struct Request<'a> {
    pub method: &'a str,
    /// the host and port the request goes to
    pub host: &'a str,
    /// the encoded path, as sent
    pub path: &'a str,
    /// the canonical (sorted, encoded) query
    pub query: &'a str,
    /// (`%Y%m%d`, `%Y%m%dT%H%M%SZ`); now when empty
    pub stamps: Option<(&'a str, &'a str)>,
    /// the hex SHA-256 of the body; empty for none
    pub payload_hash: &'a str,
    /// `application/octet-stream` for a PUT or POST, `application/xml` for a bulk delete
    pub content_type: &'a str,
    /// the base64 MD5 of the body, which a bulk delete must send (`Content-MD5`); empty for none
    pub content_md5: &'a str,
    /// `uses_kms_headers`: an upload (PUT of an object, or a multipart upload's start)
    pub kms: bool,
    /// `uses_sse_customer_headers`: a request of an object's contents (HEAD, GET, PUT, and a multipart upload's start,
    /// parts and completion)
    pub sse_customer: bool,
    /// `extra_http_headers`, checked by [`check_configured_headers`]: sent, and signed where S3 signs such a header
    pub configured: &'a [(String, String)],
}

impl<'a> Request<'a> {
    /// A request without a body.
    pub fn new(method: &'a str, host: &'a str, path: &'a str, query: &'a str) -> Self {
        Self {
            method,
            host,
            path,
            query,
            stamps: None,
            payload_hash: "",
            content_type: "",
            content_md5: "",
            kms: false,
            sse_customer: false,
            configured: &[],
        }
    }
}

/// `HTTPFSOwnedS3Headers`: the headers HTTPFS sets on S3 requests itself, by their canonical names.
const OWNED_HEADERS: [&str; 16] = [
    "Host",
    "Authorization",
    "Content-Length",
    "Content-Type",
    "Content-MD5",
    "Range",
    "If-Match",
    "x-amz-date",
    "x-amz-content-sha256",
    "x-amz-security-token",
    "x-amz-request-payer",
    "x-amz-server-side-encryption",
    "x-amz-server-side-encryption-aws-kms-key-id",
    "x-amz-server-side-encryption-customer-algorithm",
    "x-amz-server-side-encryption-customer-key",
    "x-amz-server-side-encryption-customer-key-md5",
];

/// `HTTPFSOwnedS3Headers::CanonicalName`: the canonical name of the header `name` HTTPFS sets itself, if it does.
fn owned_header(name: &str, provider: Provider) -> Option<String> {
    if let Some(owned) = OWNED_HEADERS.iter().find(|owned| owned.eq_ignore_ascii_case(name)) {
        return Some((*owned).to_string());
    }
    let gcs_owned = ["x-goog-user-project", "x-goog-if-generation-match"];
    (provider == Provider::Gcs && gcs_owned.iter().any(|owned| owned.eq_ignore_ascii_case(name)))
        .then(|| name.to_ascii_lowercase())
}

/// `CreateConfiguredS3Headers`, its checks: no two configured headers that differ only by case, and none HTTPFS sets
/// itself.
pub fn check_configured_headers(headers: &[(String, String)], provider: Provider) -> Result<()> {
    let mut names: Vec<&str> = headers.iter().map(|(name, _)| name.as_str()).collect();
    names.sort_by(|left, right| {
        left.to_ascii_lowercase()
            .cmp(&right.to_ascii_lowercase())
            .then_with(|| left.cmp(right))
    });
    for (index, name) in names.iter().enumerate() {
        if index > 0 && names[index - 1].eq_ignore_ascii_case(name) {
            return Err(invalid(format!(
                "Configured S3 headers \"{}\" and \"{name}\" differ only by case",
                names[index - 1]
            )));
        }
        if let Some(owned) = owned_header(name, provider) {
            return Err(invalid(format!(
                "Configured S3 header \"{name}\" conflicts with HTTPFS-owned header \"{owned}\""
            )));
        }
    }
    Ok(())
}

/// `NormalizeHeaderValue`: a value with its leading and trailing blanks dropped, and each run of blanks inside one
/// space.
fn normalize_header_value(value: &str) -> String {
    let mut result = String::new();
    let mut blank = false;
    for character in value.chars() {
        if character == ' ' || character == '\t' {
            blank = !result.is_empty();
            continue;
        }
        if blank {
            result.push(' ');
            blank = false;
        }
        result.push(character);
    }
    result
}

/// `GetS3DeleteContentMD5`: the base64 MD5 of a body, for `Content-MD5`.
pub fn content_md5(body: &[u8]) -> String {
    use md5::Digest as _;
    crate::client::base64(&md5::Md5::digest(body))
}

/// `S3RequestUtil::GetPayloadHash`: the hex SHA-256 of a body, empty for an empty one.
pub fn payload_hash(body: &[u8]) -> String {
    if body.is_empty() {
        return String::new();
    }
    hex(ring::digest::digest(&ring::digest::SHA256, body).as_ref())
}

/// The query of a URL that grants `method` of the object at `path` (encoded) of `host` for `seconds` from now, signed
/// with the keys of `params` (a presigned URL). The keys are not in it, but the session token of temporary ones is, of no use without them. Empty for a client without keys; None
/// where a request needs more than a signature: a bearer token, or the key of an encrypted object.
pub fn presigned_query(
    params: &AuthParams,
    method: &str,
    host: &str,
    path: &str,
    seconds: u64,
    stamps: (&str, &str),
) -> Option<String> {
    if params.sse_customer_key.is_some() || !params.user_project.is_empty() {
        return None;
    }
    match params.auth_type() {
        AuthType::Bearer => None,
        AuthType::Anonymous => Some(String::new()),
        AuthType::SigV4 => {
            let (date, datetime) = stamps;
            let scope = format!("{date}/{}/s3/aws4_request", params.region);
            let credential = format!("{}/{scope}", params.access_key_id);
            let seconds = seconds.to_string();
            let mut query = vec![
                ("X-Amz-Algorithm", "AWS4-HMAC-SHA256"),
                ("X-Amz-Credential", &credential),
                ("X-Amz-Date", datetime),
                ("X-Amz-Expires", &seconds),
                ("X-Amz-SignedHeaders", "host"),
            ];
            if !params.session_token.is_empty() {
                query.push(("X-Amz-Security-Token", &params.session_token));
            }
            if params.requester_pays {
                query.push(("x-amz-request-payer", "requester"));
            }
            let query = super::url::query(&query);
            let request = format!("{method}\n{path}\n{query}\nhost:{host}\n\nhost\nUNSIGNED-PAYLOAD");
            let signature = signature_v4(params, &request, &scope, date, datetime);
            Some(format!("{query}&X-Amz-Signature={signature}"))
        }
    }
}

/// `S3RequestUtil::CreateHeaders`: the headers to send with a request, `Host` among them.
pub fn create_headers(params: &AuthParams, request: &Request<'_>) -> Vec<(String, String)> {
    // `CreateConfiguredS3Headers`: the configured headers first, then HTTPFS's own
    let mut headers: Vec<(String, String)> = request.configured.to_vec();
    let configured = headers.len();
    if params.route.provider == Provider::Gcs && !params.user_project.is_empty() {
        headers.push(("x-goog-user-project".into(), params.user_project.clone()));
    }
    match params.auth_type() {
        AuthType::Anonymous => {
            headers.push(("Host".into(), request.host.to_string()));
        }
        AuthType::Bearer => {
            headers.push(("Authorization".into(), format!("Bearer {}", params.bearer_token)));
            headers.push(("Host".into(), request.host.to_string()));
            if !request.content_type.is_empty() {
                headers.push(("Content-Type".into(), request.content_type.into()));
            }
            if !request.content_md5.is_empty() {
                headers.push(("Content-MD5".into(), request.content_md5.into()));
            }
        }
        AuthType::SigV4 => {
            let now;
            let (date, datetime) = match request.stamps {
                Some(stamps) => stamps,
                None => {
                    now = now_stamps();
                    (now.0.as_str(), now.1.as_str())
                }
            };
            let payload_hash = if request.payload_hash.is_empty() {
                EMPTY_PAYLOAD_HASH
            } else {
                request.payload_hash
            };
            headers.push(("Host".into(), request.host.to_string()));
            headers.push(("x-amz-date".into(), datetime.to_string()));
            headers.push(("x-amz-content-sha256".into(), payload_hash.into()));
            if !params.session_token.is_empty() {
                headers.push(("x-amz-security-token".into(), params.session_token.clone()));
            }
            if request.kms && !params.kms_key_id.is_empty() {
                headers.push(("x-amz-server-side-encryption".into(), "aws:kms".into()));
                headers.push((
                    "x-amz-server-side-encryption-aws-kms-key-id".into(),
                    params.kms_key_id.clone(),
                ));
            }
            if request.sse_customer
                && let Some(key) = &params.sse_customer_key
            {
                headers.push((
                    "x-amz-server-side-encryption-customer-algorithm".into(),
                    "AES256".into(),
                ));
                headers.push((
                    "x-amz-server-side-encryption-customer-key".into(),
                    key.key().to_string(),
                ));
                headers.push((
                    "x-amz-server-side-encryption-customer-key-md5".into(),
                    key.key_md5().to_string(),
                ));
            }
            if params.requester_pays && params.route.provider != Provider::Gcs {
                headers.push(("x-amz-request-payer".into(), "requester".into()));
            }
            if !request.content_md5.is_empty() {
                headers.push(("content-md5".into(), request.content_md5.into()));
            }
            if !request.content_type.is_empty() {
                headers.push(("content-type".into(), request.content_type.into()));
            }
            // `BuildCanonicalHeaders`: a configured header's value has its whitespace normalized, HTTPFS's own not
            let mut canonical: Vec<(String, String)> = headers
                .iter()
                .enumerate()
                .filter(|(_, (name, _))| {
                    let lower = name.to_ascii_lowercase();
                    lower == "host"
                        || lower == "content-md5"
                        || lower == "content-type"
                        || lower.starts_with("x-amz-")
                        || lower.starts_with("x-goog-")
                })
                .map(|(index, (name, value))| {
                    let value = if index < configured {
                        normalize_header_value(value)
                    } else {
                        value.clone()
                    };
                    (name.to_ascii_lowercase(), value)
                })
                .collect();
            canonical.sort_by(|a, b| a.0.cmp(&b.0));
            let signed: Vec<&str> = canonical.iter().map(|(name, _)| name.as_str()).collect();
            let signed = signed.join(";");
            let mut canonical_request = format!("{}\n{}\n{}", request.method, request.path, request.query);
            for (name, value) in &canonical {
                canonical_request += &format!("\n{name}:{value}");
            }
            canonical_request += &format!("\n\n{signed}\n{payload_hash}");
            let scope = format!("{date}/{}/s3/aws4_request", params.region);
            let signature = signature_v4(params, &canonical_request, &scope, date, datetime);
            headers.push((
                "Authorization".into(),
                format!(
                    "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={signature}",
                    params.access_key_id
                ),
            ));
        }
    }
    headers
}

#[cfg(test)]
pub(crate) mod tests_support {
    use super::AuthParams;
    use pintaildb_common::file_system::FileOpener;
    use pintaildb_common::value::Value;

    /// An opener of the settings given, with no secret.
    pub(crate) struct Settings(pub Vec<(&'static str, &'static str)>);

    impl FileOpener for Settings {
        fn setting(&self, name: &str) -> Option<Value> {
            self.0
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| Value::varchar(*value))
        }
    }

    /// The parameters of `s3://bucket/k` under these settings.
    pub(crate) fn settings(pairs: &[(&'static str, &'static str)]) -> AuthParams {
        AuthParams::resolve("s3://bucket/k", &Settings(pairs.to_vec())).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::tests_support::Settings;
    use super::*;
    use pintaildb_common::file_system::NoOpener;

    #[test]
    fn scheme_aliases_are_checked_matched_and_need_an_endpoint() {
        let list = |items: &[Option<&str>]| {
            Value::list(
                LogicalType::VARCHAR,
                items
                    .iter()
                    .map(|item| item.map_or_else(|| Value::null(LogicalType::VARCHAR), Value::varchar))
                    .collect(),
            )
            .unwrap()
        };
        assert_eq!(
            normalize_aliases(&list(&[Some("OSS"), Some(" oss "), Some("c-o.s+3")])).unwrap(),
            list(&[Some("oss"), Some("c-o.s+3")])
        );
        assert_eq!(
            normalize_aliases(&Value::null(LogicalType::list(LogicalType::VARCHAR))).unwrap(),
            list(&[])
        );
        for bad in [
            "3oss", "oss://", "o ss", "", "s3a", "gs", "r2", "http", "azure", "hf", "file", "abfs",
        ] {
            assert!(normalize_aliases(&list(&[Some(bad)])).is_err(), "{bad}");
        }
        // a stored value that was not normalised is filtered, not trusted
        let prefixes = alias_prefixes(Some(&list(&[
            Some("OSS"),
            None,
            Some("s3"),
            Some("bad scheme"),
            Some("cos"),
        ])));
        assert_eq!(prefixes, ["oss://", "cos://"]);
        assert!(alias_prefixes(None).is_empty());
        // built-in schemes first; an alias is plain S3
        let route = match_scheme_with_aliases("OSS://b/k", &prefixes).unwrap();
        assert_eq!(
            (route.provider, route.prefix.as_str(), route.alias),
            (Provider::S3, "oss://", true)
        );
        assert!(!match_scheme_with_aliases("gs://b/k", &prefixes).unwrap().alias);
        assert!(match_scheme_with_aliases("ftp://b/k", &prefixes).is_none());
        assert!(match_scheme_with_aliases("oss-x://b/k", &prefixes).is_none());
        // a routed URL of a scheme that is not built in is an alias, and needs an endpoint
        let resolve =
            |path: &str, pairs: Vec<(&'static str, &'static str)>| AuthParams::resolve(path, &Settings(pairs));
        let message = resolve("oss://b/k", vec![]).unwrap_err().to_string();
        assert_eq!(
            message,
            "IO Error: An aliased URL scheme requires an endpoint; provide ENDPOINT in the secret, set s3_endpoint"
        );
        let message = resolve("oss://b/k?x", vec![]).unwrap_err().to_string();
        assert!(
            message.contains("S3 URL parameters are disabled by default"),
            "{message}"
        );
        let params = resolve(
            "oss://b/k",
            vec![("s3_endpoint", "s3.amazonaws.com"), ("s3_region", "")],
        )
        .unwrap();
        // not taken for AWS's own endpoint, which would pick the region's
        assert_eq!(params.endpoint.authority(), "s3.amazonaws.com");
        assert!(params.route.alias);
        let url = super::super::url::ParsedUrl::parse("OSS://b/k", &params).unwrap();
        assert_eq!(url.prefix, "oss://");
        assert!(
            resolve("no-scheme", vec![])
                .unwrap_err()
                .to_string()
                .contains("s3_url_scheme_aliases")
        );
    }

    #[test]
    fn url_parameters_override_the_settings_when_enabled() {
        let resolve = |path: &str, enabled: &'static str| {
            AuthParams::resolve(
                path,
                &Settings(vec![
                    ("s3_enable_deprecated_url_parameters", enabled),
                    ("s3_region", "eu-west-1"),
                ]),
            )
        };
        // off: the query is part of the key, and nothing is read from it
        let off = resolve("s3://b/k?s3_region=us-west-2&anything=1", "false").unwrap();
        assert_eq!((off.region.as_str(), off.url_parameters), ("eu-west-1", false));
        let on = resolve(
            "s3://b/k?s3_region=us-west-2&s3_access_key_id=id&s3_endpoint=127.0.0.1:9&s3_use_ssl=false&s3_url_style=path",
            "true",
        )
        .unwrap();
        assert_eq!(on.region, "us-west-2");
        assert_eq!(on.access_key_id, "id");
        assert_eq!(on.endpoint.authority(), "127.0.0.1:9");
        assert!(!on.endpoint.uses_ssl() && on.url_parameters && on.style == UrlStyle::Path);
        let message = |path: &str| resolve(path, "true").unwrap_err().message;
        assert_eq!(
            message("s3://b/k?s3_bogus=1"),
            "Invalid query parameters found. Supported parameters are:\n's3_region', 's3_access_key_id', \
             's3_secret_access_key', 's3_session_token',\n's3_endpoint', 's3_url_style', 's3_use_ssl', \
             's3_requester_pays', 's3_sse_c_key', 's3_version_id'"
        );
        assert!(message("gs://b/k?bogus").ends_with("'s3_version_id', 'gcs_user_project', 'gcs_generation'"));
        assert_eq!(
            message("s3://b/k?s3_use_ssl=yes"),
            "Incorrect setting found for s3_use_ssl, allowed values are: 'true' or 'false'"
        );
        assert_eq!(
            message("s3://b/k?s3_region=a&s3_region=b"),
            "Duplicate S3 URL query parameter 's3_region'"
        );
        assert_eq!(
            message("s3://b/k?gcs_generation=1"),
            "gcs_generation is only supported for GCS URLs"
        );
        assert_eq!(
            message("gs://b/k?gcs_generation=1&s3_version_id=opaque"),
            "gcs_generation and s3_version_id cannot be combined"
        );
        assert_eq!(message("s3://b/k?s3_version_id="), "s3_version_id cannot be empty");
        for generation in ["0", "-1", "1.0", "1e3", "18446744073709551616", ""] {
            assert_eq!(
                message(&format!("gs://b/k?gcs_generation={generation}")),
                "gcs_generation must be a positive uint64 decimal"
            );
        }
        // compatibility mode keeps the query in the key
        let compatible = AuthParams::resolve(
            "s3://b/k?s3_region=us-west-2",
            &Settings(vec![
                ("s3_enable_deprecated_url_parameters", "true"),
                ("s3_url_compatibility_mode", "true"),
            ]),
        )
        .unwrap();
        assert!(!compatible.url_parameters && compatible.region.is_empty());
    }

    /// C++'s test keys (`s3_sse_test.cpp`) and their MD5s.
    const SSE_C_KEY: &str = "MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=";
    const SSE_C_KEY_MD5: &str = "hRasmdxgYDKV3nvbahU1MA==";
    const URL_SSE_C_KEY: &str = "NGC+MSAeaf7aoO7ouZl/XHwpmf2v5ZMlPNZUr0361xQ=";
    const URL_SSE_C_KEY_MD5: &str = "stVppzwFuOlcRX0E+I8krg==";

    #[test]
    fn sse_c_keys_are_checked_and_sent_with_object_requests() {
        let key = SseCustomerKey::create(SSE_C_KEY).unwrap();
        assert_eq!((key.key(), key.key_md5()), (SSE_C_KEY, SSE_C_KEY_MD5));
        assert!(!format!("{key:?}").contains(SSE_C_KEY));
        // not base64, 31 bytes, and base64 that is not as it would be written: the error does not repeat the key
        for bad in [
            "SSE_C_KEY_SENTINEL_NOT_BASE64!",
            "MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZQ==",
            "MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWa=",
            "",
        ] {
            assert_eq!(
                SseCustomerKey::create(bad).unwrap_err().to_string(),
                "Invalid Input Error: SSE_C_KEY must be a valid base64-encoded 256-bit key"
            );
        }
        // a key comes from a secret or the URL; the URL's here, with URL parameters on
        let resolve = |path: &str, extra: &[(&'static str, &'static str)]| {
            let mut settings = vec![
                ("s3_enable_deprecated_url_parameters", "true"),
                ("s3_access_key_id", "id"),
                ("s3_secret_access_key", "secret"),
                ("s3_region", "us-east-1"),
                ("s3_endpoint", "https://127.0.0.1:9"),
            ];
            // the opener gives the first of a name: the test's own first
            settings.splice(0..0, extra.iter().copied());
            AuthParams::resolve(path, &Settings(settings))
        };
        // `+` is a space once decoded, and is put back
        let encoded = "s3://b/k?s3_sse_c_key=NGC%2BMSAeaf7aoO7ouZl%2FXHwpmf2v5ZMlPNZUr0361xQ%3D";
        let plus = "s3://b/k?s3_sse_c_key=NGC+MSAeaf7aoO7ouZl/XHwpmf2v5ZMlPNZUr0361xQ=";
        for path in [encoded, plus] {
            let params = resolve(path, &[]).unwrap();
            assert_eq!(
                params.sse_customer_key.as_ref().map(SseCustomerKey::key_md5),
                Some(URL_SSE_C_KEY_MD5)
            );
        }
        assert_eq!(resolve("s3://b/k?s3_sse_c_key=", &[]).unwrap().sse_customer_key, None);
        assert_eq!(
            resolve("s3://b/k?s3_sse_c_key=not-a-key", &[]).unwrap_err().to_string(),
            "IO Error: Incorrect setting found for s3_sse_c_key, expected a base64-encoded 256-bit key \
             (percent-encode '+' as %2B, '/' as %2F and '=' as %3D)"
        );
        // C++'s checks, in its order, before any request
        let message =
            |path: &str, extra: &[(&'static str, &'static str)]| resolve(path, extra).unwrap_err().to_string();
        assert_eq!(
            message(encoded, &[("s3_kms_key_id", "kms")]),
            "Invalid Input Error: SSE_C_KEY and KMS_KEY_ID cannot be configured together"
        );
        assert_eq!(
            message(&encoded.replace("s3://", "r2://"), &[]),
            "Invalid Input Error: SSE_C_KEY is only supported for S3-compatible endpoints"
        );
        assert_eq!(
            message(encoded, &[("s3_endpoint", "https://acct.r2.cloudflarestorage.com")]),
            "Invalid Input Error: SSE_C_KEY is only supported for S3-compatible endpoints"
        );
        assert_eq!(
            message(&encoded.replace("s3://", "gs://"), &[]),
            "Invalid Input Error: SSE_C_KEY is only supported for S3-compatible endpoints"
        );
        assert_eq!(
            message(encoded, &[("s3_endpoint", "http://127.0.0.1:9")]),
            "Invalid Input Error: SSE_C_KEY requires an HTTPS endpoint"
        );
        assert_eq!(
            message(&format!("{encoded}&s3_secret_access_key="), &[]),
            "Invalid Input Error: SSE_C_KEY requires both KEY_ID and SECRET for signed S3 requests"
        );
        // the three headers, signed, on the requests that ask for them only
        let params = resolve(encoded, &[]).unwrap();
        let stamps = Some(("20240101", "20240101T000000Z"));
        for sse_customer in [true, false] {
            let headers = create_headers(
                &params,
                &Request {
                    stamps,
                    sse_customer,
                    ..Request::new("GET", "127.0.0.1:9", "/b/k", "")
                },
            );
            let expected = if sse_customer {
                ["AES256", URL_SSE_C_KEY, URL_SSE_C_KEY_MD5]
            } else {
                ["", "", ""]
            };
            assert_eq!(
                [
                    header(&headers, "x-amz-server-side-encryption-customer-algorithm"),
                    header(&headers, "x-amz-server-side-encryption-customer-key"),
                    header(&headers, "x-amz-server-side-encryption-customer-key-md5"),
                ],
                expected
            );
            assert_eq!(
                header(&headers, "Authorization").contains(
                    "x-amz-server-side-encryption-customer-algorithm;x-amz-server-side-encryption-customer-key;\
                     x-amz-server-side-encryption-customer-key-md5"
                ),
                sse_customer
            );
        }
    }

    #[test]
    fn content_md5_is_base64() {
        assert_eq!(content_md5(b""), "1B2M2Y8AsgTpgAmY7PhCfg==");
        assert_eq!(content_md5(b"abc"), "kAFQmDzST7DWlj99KOF/cg==");
    }

    fn header<'a>(headers: &'a [(String, String)], name: &str) -> &'a str {
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map_or("", |(_, value)| value)
    }

    /// C++'s `S3 request signing remains deterministic` (s3_request_test.cpp): AWS's example keys.
    #[test]
    fn signs_as_cpp_does() {
        let settings = Settings(vec![
            ("s3_region", "us-east-1"),
            ("s3_access_key_id", "AKIAIOSFODNN7EXAMPLE"),
            ("s3_secret_access_key", "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"),
            ("s3_endpoint", "s3.amazonaws.com"),
            ("s3_url_style", "virtual"),
        ]);
        let params = AuthParams::resolve("s3://examplebucket/test.txt", &settings).unwrap();
        let url = super::super::url::ParsedUrl::parse("s3://examplebucket/test.txt", &params).unwrap();
        assert_eq!(url.host, "examplebucket.s3.us-east-1.amazonaws.com");
        // C++'s test gives the endpoint directly, as s3.amazonaws.com; the signature does not depend on it but on Host
        let headers = create_headers(
            &params,
            &Request {
                stamps: Some(("20130524", "20130524T000000Z")),
                ..Request::new("GET", "examplebucket.s3.amazonaws.com", &url.encoded_path, "")
            },
        );
        assert_eq!(header(&headers, "Host"), "examplebucket.s3.amazonaws.com");
        assert_eq!(header(&headers, "x-amz-content-sha256"), EMPTY_PAYLOAD_HASH);
        assert_eq!(
            header(&headers, "Authorization"),
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;x-amz-content-sha256;x-amz-date, \
             Signature=df548e2ce037944d03f3e68682813b093763996d597cf890ca3d9037fd231eb4"
        );
    }

    /// The example of "Authenticating Requests: Using Query Parameters" in the S3 API reference.
    #[test]
    fn a_presigned_url_is_signed_as_s3_documents_it() {
        use super::tests_support::settings;
        let params = settings(&[
            ("s3_region", "us-east-1"),
            ("s3_access_key_id", "AKIAIOSFODNN7EXAMPLE"),
            ("s3_secret_access_key", "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"),
        ]);
        let stamps = ("20130524", "20130524T000000Z");
        let host = "examplebucket.s3.amazonaws.com";
        assert_eq!(
            presigned_query(&params, "GET", host, "/test.txt", 86_400, stamps).unwrap(),
            "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2F\
             aws4_request&X-Amz-Date=20130524T000000Z&X-Amz-Expires=86400&X-Amz-SignedHeaders=host&X-Amz-Signature=\
             aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
        );
        let anonymous = settings(&[("s3_region", "us-east-1")]);
        assert_eq!(
            presigned_query(&anonymous, "GET", host, "/test.txt", 60, stamps).as_deref(),
            Some("")
        );
    }

    #[test]
    fn configured_headers_are_checked_sent_and_signed() {
        let header_list = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect()
        };
        // C++'s owned headers, in any case, and two that differ only by case
        let error = check_configured_headers(&header_list(&[("RANGE", "x")]), Provider::S3).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Configured S3 header \"RANGE\" conflicts with HTTPFS-owned header \"Range\""),
            "{error}"
        );
        let error = check_configured_headers(&header_list(&[("X-AMZ-DATE", "x")]), Provider::S3).unwrap_err();
        assert!(
            error.to_string().contains("HTTPFS-owned header \"x-amz-date\""),
            "{error}"
        );
        let user_project = header_list(&[("X-Goog-User-Project", "p")]);
        assert!(check_configured_headers(&user_project, Provider::S3).is_ok());
        let error = check_configured_headers(&user_project, Provider::Gcs).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("HTTPFS-owned header \"x-goog-user-project\""),
            "{error}"
        );
        let duplicate = header_list(&[("x-amz-meta-duplicate", "two"), ("X-Amz-Meta-Duplicate", "one")]);
        let error = check_configured_headers(&duplicate, Provider::S3).unwrap_err();
        assert!(
            error.to_string().contains(
                "Configured S3 headers \"X-Amz-Meta-Duplicate\" and \"x-amz-meta-duplicate\" differ only by case"
            ),
            "{error}"
        );
        // sent as given; signed where S3 signs such a header, with blanks normalized
        assert_eq!(normalize_header_value("  a \t b  c "), "a b c");
        let settings = Settings(vec![
            ("s3_region", "us-east-1"),
            ("s3_access_key_id", "key"),
            ("s3_secret_access_key", "secret"),
        ]);
        let params = AuthParams::resolve("s3://bucket/key", &settings).unwrap();
        let configured = header_list(&[("X-Amz-Meta-Layer", " a  b "), ("X-Trace", "t")]);
        let headers = create_headers(
            &params,
            &Request {
                configured: &configured,
                ..Request::new("GET", "h", "/key", "")
            },
        );
        assert_eq!(header(&headers, "X-Amz-Meta-Layer"), " a  b ");
        assert_eq!(header(&headers, "X-Trace"), "t");
        assert!(
            header(&headers, "Authorization")
                .contains("SignedHeaders=host;x-amz-content-sha256;x-amz-date;x-amz-meta-layer,"),
            "{}",
            header(&headers, "Authorization")
        );
    }

    #[test]
    fn anonymous_and_bearer_requests_are_not_signed() {
        let params = AuthParams::resolve("s3://bucket/key", &NoOpener).unwrap();
        // no keys, no region: the global endpoint, unsigned
        assert_eq!(params.endpoint.host(), "s3.amazonaws.com");
        let request = Request::new("GET", "h", "/key", "");
        let headers = create_headers(&params, &request);
        assert_eq!(header(&headers, "Authorization"), "");
        let gcs = AuthParams {
            bearer_token: "token".into(),
            ..AuthParams::resolve("gs://bucket/key", &NoOpener).unwrap()
        };
        assert_eq!(gcs.endpoint.host(), "storage.googleapis.com");
        assert_eq!(gcs.style, UrlStyle::Path);
        assert_eq!(header(&create_headers(&gcs, &request), "Authorization"), "Bearer token");
    }

    #[test]
    fn regions_choose_aws_endpoints() {
        let keys = |region: &'static str| {
            Settings(vec![
                ("s3_access_key_id", "k"),
                ("s3_secret_access_key", "s"),
                ("s3_region", region),
            ])
        };
        let params = AuthParams::resolve("s3://b/k", &keys("eu-west-1")).unwrap();
        assert_eq!(params.endpoint.host(), "s3.eu-west-1.amazonaws.com");
        // keys without a region: us-east-1
        let params = AuthParams::resolve("s3://b/k", &keys("")).unwrap();
        assert_eq!(
            (params.region.as_str(), params.endpoint.host()),
            ("us-east-1", "s3.us-east-1.amazonaws.com")
        );
        assert_eq!(
            params.with_region("ap-south-1").unwrap().endpoint.host(),
            "s3.ap-south-1.amazonaws.com"
        );
        // an endpoint of its own keeps its host
        let minio = Settings(vec![("s3_endpoint", "localhost:9000"), ("s3_use_ssl", "false")]);
        let params = AuthParams::resolve("s3://b/k", &minio).unwrap();
        assert_eq!(
            (params.endpoint.authority(), params.endpoint.uses_ssl()),
            ("localhost:9000".into(), false)
        );
        assert_eq!(
            AuthParams::resolve("r2://b/k", &NoOpener).err().unwrap().to_string(),
            "IO Error: R2 requires an endpoint; set ACCOUNT_ID or ENDPOINT in the R2 secret"
        );
        assert!(
            AuthParams::resolve("s3://b/k", &Settings(vec![("s3_url_style", "sideways")]))
                .err()
                .unwrap()
                .to_string()
                .contains("Invalid S3 URL style 'sideways'")
        );
    }
}
