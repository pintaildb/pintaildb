//! The credential chain against a fixed environment, config files in a temporary directory and a local mock of the
//! AWS endpoints (instance metadata, container credentials, STS, the SSO portal). Nothing here reads the
//! environment, files or credentials of the machine the tests run on.

use pintaildb_aws::{ChainRequest, Credentials, Environment, resolve};
use pintaildb_common::ErrorKind;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

/// A request the mock got.
#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

type Handler = Box<dyn Fn(&Seen) -> (u16, String) + Send + Sync>;

/// An HTTP/1.1 server on a local port that answers each request with `handler`, one connection at a time.
struct Mock {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Mock {
    fn start(handler: Handler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let mut parts = line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let path = parts.next().unwrap_or_default().to_string();
                    let mut headers = Vec::new();
                    loop {
                        let mut header = String::new();
                        reader.read_line(&mut header).unwrap();
                        let header = header.trim_end();
                        if header.is_empty() {
                            break;
                        }
                        let (name, value) = header.split_once(':').unwrap();
                        headers.push((name.trim().to_string(), value.trim().to_string()));
                    }
                    let length: usize = headers
                        .iter()
                        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                        .map_or(0, |(_, value)| value.parse().unwrap());
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    let request = Seen {
                        method,
                        path,
                        headers,
                        body: String::from_utf8_lossy(&body).into_owned(),
                    };
                    let (status, answer) = handler(&request);
                    log.lock().unwrap().push(request);
                    let response = format!(
                        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{answer}",
                        answer.len()
                    );
                    if stream.write_all(response.as_bytes()).is_err() {
                        break;
                    }
                }
            }
        });
        Self { url, seen }
    }

    fn requests(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

/// A temporary directory, removed when dropped.
struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "pintail-aws-{name}-{}-{}",
            std::process::id(),
            pintaildb_aws::now_ms()
        ));
        std::fs::create_dir_all(path.join(".aws")).unwrap();
        Self(path)
    }

    fn path(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }

    fn write(&self, relative: &str, text: &str) -> String {
        let path = self.0.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path.to_string_lossy().into_owned()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An environment with only `HOME`, the metadata service switched off, and `extra`.
fn environment(home: &TempDir, extra: &[(&str, &str)]) -> Environment {
    let mut variables = vec![("HOME", home.path()), ("AWS_EC2_METADATA_DISABLED", "true".to_string())];
    variables.extend(extra.iter().map(|(name, value)| (*name, value.to_string())));
    let borrowed: Vec<(&str, &str)> = variables.iter().map(|(name, value)| (*name, value.as_str())).collect();
    Environment::fixed(&borrowed)
}

fn request(chain: &str) -> ChainRequest {
    ChainRequest {
        external_access: true,
        secret_type: "s3".into(),
        chain: chain.into(),
        ..Default::default()
    }
}

fn keys(credentials: &Option<Credentials>) -> (String, String, String) {
    let credentials = credentials.as_ref().expect("credentials");
    (
        credentials.access_key_id.clone(),
        credentials.secret_access_key.clone(),
        credentials.session_token.clone(),
    )
}

const STS_ANSWER: &str = "<AssumeRoleResponse><AssumeRoleResult><Credentials><AccessKeyId>ASIASTS</AccessKeyId>\
    <SecretAccessKey>sts-secret</SecretAccessKey><SessionToken>sts-token</SessionToken>\
    <Expiration>2099-01-01T00:00:00Z</Expiration></Credentials></AssumeRoleResult></AssumeRoleResponse>";

#[test]
fn environment_variables() {
    let home = TempDir::new("env");
    let env = environment(
        &home,
        &[
            ("AWS_ACCESS_KEY_ID", "AKENV"),
            ("AWS_SECRET_ACCESS_KEY", "env-secret"),
            ("AWS_SESSION_TOKEN", "env-token"),
            ("AWS_REGION", "eu-north-1"),
        ],
    );
    let resolved = resolve(&env, &request("env")).unwrap();
    assert_eq!(
        keys(&resolved.credentials),
        ("AKENV".into(), "env-secret".into(), "env-token".into())
    );
    assert_eq!(resolved.region, "eu-north-1");
    assert_eq!(resolved.profile, "default");
    // the default chain starts with the environment too
    let resolved = resolve(&env, &request("")).unwrap();
    assert_eq!(keys(&resolved.credentials).0, "AKENV");

    // without them, `env` finds nothing: an error unless VALIDATION 'none'
    let env = environment(&home, &[]);
    let error = resolve(&env, &request("env")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidConfiguration);
    assert_eq!(
        error.message,
        "Secret Validation Failure: during `create` using the following:\nProfile: 'default'\nCredential Chain: 'env'\n"
    );
    let mut lenient = request("env");
    lenient.validation = "NONE".into();
    let resolved = resolve(&env, &lenient).unwrap();
    assert!(resolved.credentials.is_none());
    assert!(resolved.region_missing);
}

#[test]
fn profiles_of_the_config_and_credentials_files() {
    let home = TempDir::new("profiles");
    home.write(
        ".aws/config",
        "[default]\nregion = us-west-2\n[profile dev]\nregion = ap-south-1\n[profile empty]\nregion = sa-east-1\n",
    );
    home.write(
        ".aws/credentials",
        "[default]\naws_access_key_id = AKDEFAULT\naws_secret_access_key = default-secret\n[dev]\naws_access_key_id = \
         AKDEV\naws_secret_access_key = dev-secret\naws_session_token = dev-token\n",
    );
    let env = environment(&home, &[]);
    let resolved = resolve(&env, &request("config")).unwrap();
    assert_eq!(keys(&resolved.credentials).0, "AKDEFAULT");
    assert_eq!(resolved.region, "us-west-2");

    let mut dev = request("config");
    dev.profile = "dev".into();
    let resolved = resolve(&env, &dev).unwrap();
    assert_eq!(
        keys(&resolved.credentials),
        ("AKDEV".into(), "dev-secret".into(), "dev-token".into())
    );
    assert_eq!(resolved.region, "ap-south-1");

    // AWS_PROFILE picks the profile; REGION and the s3_region setting win over the profile's region
    let env_dev = environment(&home, &[("AWS_PROFILE", "dev")]);
    let mut given = request("");
    given.s3_region_setting = Some("me-south-1".into());
    let resolved = resolve(&env_dev, &given).unwrap();
    assert_eq!(keys(&resolved.credentials).0, "AKDEV");
    assert_eq!(resolved.region, "me-south-1");
    given.region = "af-south-1".into();
    assert_eq!(resolve(&env_dev, &given).unwrap().region, "af-south-1");

    // PROFILE without CHAIN reads that profile's keys alone
    let mut profile_only = request("");
    profile_only.profile = "empty".into();
    profile_only.profile_given = true;
    let error = resolve(&env, &profile_only).unwrap_err();
    assert!(
        error.message.starts_with("Secret Validation Failure: during `create`"),
        "{}",
        error.message
    );
    assert!(error.message.contains("Profile: 'empty'\nCredential Chain: 'config'\n"));

    // a profile the config file does not have
    let mut missing = request("config");
    missing.profile = "nope".into();
    let error = resolve(&env, &missing).unwrap_err();
    assert_eq!(
        error.message,
        format!(
            "Secret Validation Failure: no profile 'nope' found in config file {}/.aws/config",
            home.path()
        )
    );
    missing.validation = "none".into();
    assert!(resolve(&env, &missing).unwrap().credentials.is_none());

    // AWS_CONFIG_FILE and AWS_SHARED_CREDENTIALS_FILE move the files
    let other = home.write("elsewhere/config", "[profile moved]\nregion = eu-west-3\n");
    let other_credentials = home.write(
        "elsewhere/credentials",
        "[moved]\naws_access_key_id = AKMOVED\naws_secret_access_key = moved\n",
    );
    let env = environment(
        &home,
        &[
            ("AWS_CONFIG_FILE", &other),
            ("AWS_SHARED_CREDENTIALS_FILE", &other_credentials),
        ],
    );
    let mut moved = request("config");
    moved.profile = "moved".into();
    let resolved = resolve(&env, &moved).unwrap();
    assert_eq!(keys(&resolved.credentials).0, "AKMOVED");
    assert_eq!(resolved.region, "eu-west-3");
}

#[test]
fn errors_of_the_options() {
    let home = TempDir::new("errors");
    let env = environment(&home, &[]);
    let mut no_external = request("env");
    no_external.external_access = false;
    let error = resolve(&env, &no_external).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Permission);

    let error = resolve(&env, &request("sts")).unwrap_err();
    assert_eq!(
        error.message,
        "Chain value 'STS' is only supported with an ASSUME_ROLE_ARN value. If the selected profile uses STS, add \
         \"CHAIN 'config'\""
    );
    let error = resolve(&env, &request("env;bogus")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidInput);
    assert_eq!(
        error.message,
        "Unknown provider found while parsing AWS credential chain string: 'bogus'"
    );
    let error = resolve(&env, &request("container")).unwrap_err();
    assert!(
        error
            .message
            .starts_with("Chain value 'container' requires container credentials")
    );

    let mut role_without_chain = request("");
    role_without_chain.assume_role_arn = "arn:aws:iam::1:role/r".into();
    assert_eq!(
        resolve(&env, &role_without_chain).unwrap_err().message,
        "Must pass CHAIN value when passing ASSUME_ROLE_ARN"
    );
    let mut bad_validation = request("env");
    bad_validation.validation = "Nonsense".into();
    assert_eq!(
        resolve(&env, &bad_validation).unwrap_err().message,
        "Unknown AWS validation mode: `nonsense`"
    );

    // the default chain finds nothing: the `config` chain needs the profile
    let error = resolve(&env, &request("")).unwrap_err();
    assert_eq!(
        error.message,
        format!(
            "Secret Validation Failure: no profile 'default' found in config file {}/.aws/config",
            home.path()
        )
    );

    // a chain that generates credentials says so
    let mut sso = request("sso");
    sso.profile = "p".into();
    let error = resolve(&env, &sso).unwrap_err();
    assert_eq!(
        error.message,
        "Secret Validation Failure: during `generate` using the following:\nProfile: 'p'\nCredential Chain: 'sso'\n"
    );

    // a role in the profile and in the statement is ambiguous
    home.write(
        ".aws/config",
        "[profile r]\nrole_arn = arn:aws:iam::1:role/a\nexternal_id = e1\n",
    );
    let mut ambiguous = request("config");
    ambiguous.profile = "r".into();
    ambiguous.assume_role_arn = "arn:aws:iam::1:role/b".into();
    assert_eq!(
        resolve(&env, &ambiguous).unwrap_err().message,
        "Ambiguous role arn. Role_arn 'arn:aws:iam::1:role/a' defined in profile 'r'. Role_arn \
         'arn:aws:iam::1:role/b' defined in secret statement"
    );
    ambiguous.assume_role_arn = String::new();
    ambiguous.external_id = "e2".into();
    assert_eq!(
        resolve(&env, &ambiguous).unwrap_err().message,
        "Ambiguous external id. external_id 'e1' defined in profile 'r'. external_id 'e2' defined in secret statement"
    );

    // rds needs a chain, and the chain is checked
    let mut rds = request("");
    rds.secret_type = "rds".into();
    assert_eq!(
        resolve(&env, &rds).unwrap_err().message,
        "Invalid RDS secret parameters, 'CHAIN' option must be specified"
    );
    rds.chain = "env".into();
    assert!(resolve(&env, &rds).unwrap().credentials.is_none());
}

#[test]
fn instance_metadata_v2() {
    let mock = Mock::start(Box::new(|request: &Seen| {
        match (request.method.as_str(), request.path.as_str()) {
            ("PUT", "/latest/api/token") => (200, "imds-session".into()),
            ("GET", path) if request.header("x-aws-ec2-metadata-token") != Some("imds-session") => {
                (401, format!("no token for {path}"))
            }
            ("GET", "/latest/meta-data/iam/security-credentials/") => (200, "my-role\n".into()),
            ("GET", "/latest/meta-data/iam/security-credentials/my-role") => (
                200,
                r#"{"Code":"Success","AccessKeyId":"ASIAIMDS","SecretAccessKey":"imds-secret","Token":"imds-token",
                "Expiration":"2099-06-01T12:00:00Z"}"#
                    .into(),
            ),
            _ => (404, String::new()),
        }
    }));
    let home = TempDir::new("imds");
    let env = Environment::fixed(&[("HOME", &home.path()), ("AWS_EC2_METADATA_SERVICE_ENDPOINT", &mock.url)]);
    let resolved = resolve(&env, &request("instance")).unwrap();
    assert_eq!(
        keys(&resolved.credentials),
        ("ASIAIMDS".into(), "imds-secret".into(), "imds-token".into())
    );
    assert_eq!(
        resolved.credentials.unwrap().expiration_ms,
        pintaildb_aws::parse_iso8601_ms("2099-06-01T12:00:00Z")
    );
    let token_request = &mock.requests()[0];
    assert_eq!(
        token_request.header("x-aws-ec2-metadata-token-ttl-seconds"),
        Some("21600")
    );

    // the default chain ends with it
    let resolved = resolve(&env, &request("")).unwrap();
    assert_eq!(keys(&resolved.credentials).0, "ASIAIMDS");

    // switched off, it finds nothing
    let env = Environment::fixed(&[
        ("HOME", &home.path()),
        ("AWS_EC2_METADATA_SERVICE_ENDPOINT", &mock.url),
        ("AWS_EC2_METADATA_DISABLED", "true"),
    ]);
    let mut lenient = request("instance");
    lenient.validation = "none".into();
    assert!(resolve(&env, &lenient).unwrap().credentials.is_none());
}

#[test]
fn container_credentials() {
    let mock = Mock::start(Box::new(|request: &Seen| {
        if request.path == "/v2/credentials/task" && request.header("authorization") == Some("container-auth") {
            (
                200,
                r#"{"AccessKeyId":"ASIAECS","SecretAccessKey":"ecs-secret","Token":"ecs-token",
                    "Expiration":"2099-01-01T00:00:00Z"}"#
                    .into(),
            )
        } else {
            (403, String::new())
        }
    }));
    let home = TempDir::new("container");
    let uri = format!("{}/v2/credentials/task", mock.url);
    let env = environment(
        &home,
        &[
            ("AWS_CONTAINER_CREDENTIALS_FULL_URI", &uri),
            ("AWS_CONTAINER_AUTHORIZATION_TOKEN", "container-auth"),
        ],
    );
    let resolved = resolve(&env, &request("container")).unwrap();
    assert_eq!(
        keys(&resolved.credentials),
        ("ASIAECS".into(), "ecs-secret".into(), "ecs-token".into())
    );

    // the token can come from a file
    let token_file = home.write("token", "container-auth\n");
    let env = environment(
        &home,
        &[
            ("AWS_CONTAINER_CREDENTIALS_FULL_URI", &uri),
            ("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE", &token_file),
        ],
    );
    assert_eq!(keys(&resolve(&env, &request("")).unwrap().credentials).0, "ASIAECS");

    // a full URI that is neither HTTPS nor local is not used
    let env = environment(
        &home,
        &[("AWS_CONTAINER_CREDENTIALS_FULL_URI", "http://example.com/creds")],
    );
    assert!(resolve(&env, &request("container")).is_err());
}

#[test]
fn sts_assume_role() {
    let mock = Mock::start(Box::new(|request: &Seen| {
        let signed = request.header("authorization").is_some_and(|auth| {
            auth.starts_with("AWS4-HMAC-SHA256 Credential=AKSOURCE/") && auth.contains("/sts/aws4_request")
        });
        if request.method == "POST" && signed && request.body.contains("Action=AssumeRole&") {
            (200, STS_ANSWER.into())
        } else {
            (
                403,
                "<ErrorResponse><Error><Code>AccessDenied</Code></Error></ErrorResponse>".into(),
            )
        }
    }));
    let home = TempDir::new("sts");
    home.write(
        ".aws/config",
        "[profile base]\nregion = eu-west-1\n[profile assume]\nrole_arn = arn:aws:iam::123:role/from-profile\n\
         source_profile = base\nexternal_id = ext-profile\n",
    );
    home.write(
        ".aws/credentials",
        "[base]\naws_access_key_id = AKSOURCE\naws_secret_access_key = source-secret\n",
    );
    let env = environment(&home, &[("AWS_ENDPOINT_URL_STS", &mock.url)]);

    // the sts chain: ASSUME_ROLE_ARN, with the source profile's keys
    let mut sts = request("sts");
    sts.profile = "assume".into();
    sts.assume_role_arn = "arn:aws:iam::123:role/given".into();
    sts.external_id = "ext-given".into();
    let before = pintaildb_aws::now_ms();
    let resolved = resolve(&env, &sts).unwrap();
    assert_eq!(
        keys(&resolved.credentials),
        ("ASIASTS".into(), "sts-secret".into(), "sts-token".into())
    );
    // C++ says now + 300 s for the sts chain
    let expiration = resolved.credentials.unwrap().expiration_ms.unwrap();
    assert!(expiration >= before + 300_000 && expiration <= pintaildb_aws::now_ms() + 300_000);
    let body = &mock.requests()[0].body;
    assert!(
        body.contains("RoleArn=arn%3Aaws%3Aiam%3A%3A123%3Arole%2Fgiven"),
        "{body}"
    );
    assert!(body.contains("ExternalId=ext-given"), "{body}");
    assert!(body.contains("DurationSeconds=900"), "{body}");

    // the config chain with a profile that names a role assumes it, and keeps STS's expiry
    let mut config = request("config");
    config.profile = "assume".into();
    let resolved = resolve(&env, &config).unwrap();
    assert_eq!(keys(&resolved.credentials).0, "ASIASTS");
    assert_eq!(
        resolved.credentials.unwrap().expiration_ms,
        pintaildb_aws::parse_iso8601_ms("2099-01-01T00:00:00Z")
    );
    let body = &mock.requests()[1].body;
    assert!(
        body.contains("from-profile") && body.contains("ExternalId=ext-profile"),
        "{body}"
    );

    // and so does the default chain, through `config`, when nothing else has credentials
    let env_assume = environment(&home, &[("AWS_ENDPOINT_URL_STS", &mock.url), ("AWS_PROFILE", "assume")]);
    let resolved = resolve(&env_assume, &request("")).unwrap();
    assert_eq!(resolved.chain, "config");
    assert_eq!(keys(&resolved.credentials).0, "ASIASTS");

    // STS refusing gives the validation error
    home.write(
        ".aws/credentials",
        "[base]\naws_access_key_id = AKOTHER\naws_secret_access_key = x\n",
    );
    let error = resolve(&env, &sts).unwrap_err();
    assert_eq!(
        error.message,
        "Secret Validation Failure: during `generate` using the following:\nProfile: 'assume'\nCredential Chain: \
         'sts'\nRole-arn: 'arn:aws:iam::123:role/given'\nExternal-id: 'ext-given'\n"
    );
}

#[test]
fn sts_web_identity() {
    let mock = Mock::start(Box::new(|request: &Seen| {
        if request.header("authorization").is_none()
            && request.body.contains("Action=AssumeRoleWithWebIdentity")
            && request.body.contains("WebIdentityToken=jwt-token")
        {
            (200, STS_ANSWER.replace("AssumeRole", "AssumeRoleWithWebIdentity"))
        } else {
            (400, String::new())
        }
    }));
    let home = TempDir::new("web");
    let token_file = home.write("token", "jwt-token\n");
    let env = environment(
        &home,
        &[
            ("AWS_ENDPOINT_URL_STS", &mock.url),
            ("AWS_ROLE_ARN", "arn:aws:iam::1:role/web"),
            ("AWS_WEB_IDENTITY_TOKEN_FILE", &token_file),
            ("AWS_ROLE_SESSION_NAME", "session-from-env"),
        ],
    );
    let resolved = resolve(&env, &request("web_identity")).unwrap();
    assert_eq!(keys(&resolved.credentials).0, "ASIASTS");
    assert!(mock.requests()[0].body.contains("RoleSessionName=session-from-env"));

    // what the statement gives wins over the environment
    let other_token = home.write("other", "jwt-token");
    let mut given = request("web_identity");
    given.assume_role_arn = "arn:aws:iam::1:role/given".into();
    given.web_identity_token_file = other_token;
    given.session_name = "given-session".into();
    resolve(&env, &given).unwrap();
    let body = &mock.requests()[1].body;
    assert!(
        body.contains("role%2Fgiven") && body.contains("RoleSessionName=given-session"),
        "{body}"
    );

    // without a role, nothing
    let env = environment(&home, &[("AWS_ENDPOINT_URL_STS", &mock.url)]);
    let error = resolve(&env, &request("web_identity")).unwrap_err();
    assert!(error.message.contains("during `generate`") && error.message.contains("Credential Chain: 'web_identity'"));
}

#[test]
fn sso_role_credentials() {
    let mock = Mock::start(Box::new(|request: &Seen| {
        if request.path == "/federation/credentials?account_id=111122223333&role_name=Reader"
            && request.header("x-amz-sso_bearer_token") == Some("sso-access-token")
        {
            (
                200,
                r#"{"roleCredentials":{"accessKeyId":"ASIASSO","secretAccessKey":"sso-secret",
                    "sessionToken":"sso-token","expiration":4070908800000}}"#
                    .into(),
            )
        } else {
            (401, String::new())
        }
    }));
    let home = TempDir::new("sso");
    home.write(
        ".aws/config",
        "[profile legacy]\nsso_start_url = https://corp.awsapps.com/start\nsso_region = us-east-1\nsso_account_id = \
         111122223333\nsso_role_name = Reader\n[profile session]\nsso_session = corp\nsso_account_id = \
         111122223333\nsso_role_name = Reader\n[sso-session corp]\nsso_start_url = \
         https://corp.awsapps.com/start\nsso_region = us-east-1\n",
    );
    let token = r#"{"accessToken":"sso-access-token","expiresAt":"2099-01-01T00:00:00Z"}"#;
    use sha1::Digest as _;
    let cached = |key: &str| {
        format!(
            ".aws/sso/cache/{}.json",
            pintaildb_aws::hex(&sha1::Sha1::digest(key.as_bytes()))
        )
    };
    home.write(&cached("https://corp.awsapps.com/start"), token);
    home.write(&cached("corp"), token);
    let env = environment(&home, &[("AWS_ENDPOINT_URL_SSO", &mock.url)]);
    for profile in ["legacy", "session"] {
        let mut sso = request("sso");
        sso.profile = profile.into();
        let resolved = resolve(&env, &sso).unwrap();
        assert_eq!(
            keys(&resolved.credentials),
            ("ASIASSO".into(), "sso-secret".into(), "sso-token".into())
        );
        assert_eq!(resolved.credentials.unwrap().expiration_ms, Some(4_070_908_800_000));
    }

    // an expired token is not used
    home.write(
        &cached("corp"),
        r#"{"accessToken":"sso-access-token","expiresAt":"2000-01-01T00:00:00Z"}"#,
    );
    let mut sso = request("sso");
    sso.profile = "session".into();
    assert!(resolve(&env, &sso).is_err());
}

#[test]
fn credential_process() {
    let home = TempDir::new("process");
    let script = home.write(
        "creds.sh",
        "#!/bin/sh\necho '{\"Version\": 1, \"AccessKeyId\": \"AKPROC\", \"SecretAccessKey\": \"proc-secret\", \
         \"SessionToken\": \"proc-token\", \"Expiration\": \"2099-01-01T00:00:00Z\"}'\n",
    );
    home.write(".aws/config", &format!("[default]\ncredential_process = sh {script}\n"));
    let env = environment(&home, &[]);
    let resolved = resolve(&env, &request("process")).unwrap();
    assert_eq!(
        keys(&resolved.credentials),
        ("AKPROC".into(), "proc-secret".into(), "proc-token".into())
    );
    // the default chain has it after the profile's keys
    assert_eq!(keys(&resolve(&env, &request("")).unwrap().credentials).0, "AKPROC");
}
