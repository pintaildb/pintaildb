//! The aws extension, built in: `credential_chain` secrets made from a fixed environment and config files in a
//! temporary directory (never the machine's own), the `aws_default` secrets `LOAD aws` adds, `load_aws_credentials`,
//! and a secret refreshed when S3 (the test's own server) refuses its credentials.
//!
//! The environment the provider reads is process-wide ([`pintaildb_aws::set_system_environment`]), so the tests run
//! one at a time.

use pintaildb::Database;
use pintaildb_httpfs::test_server::{S3Credentials, TestServer};
use std::sync::Mutex;

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn rows(connection: &mut pintaildb::Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| {
                    let value = result.value(column, row);
                    if value.is_null() {
                        "NULL".to_string()
                    } else {
                        value.try_to_string().unwrap()
                    }
                })
                .collect()
        })
        .collect()
}

fn error(connection: &mut pintaildb::Connection, sql: &str) -> String {
    connection
        .query(sql)
        .err()
        .unwrap_or_else(|| panic!("{sql} ran"))
        .to_string()
}

/// A temporary home directory with `.aws/`, and the environment of only it.
struct Home(std::path::PathBuf);

impl Home {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("pintail-aws-sql-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(path.join(".aws")).unwrap();
        Self(path)
    }

    fn path(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }

    fn write(&self, relative: &str, text: &str) -> String {
        let path = self.0.join(relative);
        std::fs::write(&path, text).unwrap();
        path.to_string_lossy().into_owned()
    }

    /// The environment the provider reads: this home, the instance metadata off, and `extra`.
    fn use_environment(&self, extra: &[(&str, &str)]) {
        let home = self.path();
        let mut variables = vec![("HOME", home.as_str()), ("AWS_EC2_METADATA_DISABLED", "true")];
        variables.extend_from_slice(extra);
        pintaildb_aws::set_system_environment(Some(pintaildb_aws::Environment::fixed(&variables)));
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        pintaildb_aws::set_system_environment(None);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn credential_chain_secrets() {
    let _guard = ONE_AT_A_TIME.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let home = Home::new("secrets");
    home.write(
        ".aws/config",
        "[default]\nregion = eu-central-1\n[profile dev]\nregion = ap-south-1\n",
    );
    home.write(
        ".aws/credentials",
        "[dev]\naws_access_key_id = AKDEV\naws_secret_access_key = dev-secret\n",
    );
    home.use_environment(&[("AWS_ACCESS_KEY_ID", "AKENV"), ("AWS_SECRET_ACCESS_KEY", "env-secret")]);
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("SET allow_persistent_secrets = false").unwrap();
    connection
        .query(
            "CREATE SECRET e (TYPE s3, PROVIDER credential_chain, CHAIN 'env');
             CREATE SECRET d (TYPE s3, PROVIDER credential_chain, CHAIN 'config', PROFILE 'dev', REFRESH 'auto');
             CREATE SECRET o (TYPE s3, PROVIDER credential_chain, CHAIN 'env', KEY_ID 'given', REGION 'us-east-2',
                 ENDPOINT 'localhost:1', URL_STYLE 'path', USE_SSL false);
             CREATE SECRET g (TYPE gcs, PROVIDER credential_chain, VALIDATION 'none', CHAIN 'sso');
             CREATE SECRET r (TYPE r2, PROVIDER credential_chain, CHAIN 'env', ACCOUNT_ID 'acc');
             CREATE SECRET a (TYPE aws, PROVIDER credential_chain);
             CREATE SECRET n (TYPE s3, PROVIDER none, SCOPE 's3://open');",
        )
        .unwrap();
    assert_eq!(
        rows(
            &mut connection,
            "SELECT name, type, provider, scope, secret_string FROM pintaildb_secrets() ORDER BY name"
        ),
        vec![
            vec![
                "a",
                "aws",
                "credential_chain",
                "['']",
                "name=a;type=aws;provider=credential_chain;serializable=true;scope=;key_id=AKENV;region=eu-central-1;\
                 secret=redacted;session_token=redacted"
            ],
            vec![
                "d",
                "s3",
                "credential_chain",
                "['s3://', 's3n://', 's3a://']",
                "name=d;type=s3;provider=credential_chain;serializable=true;scope=s3://,s3n://,s3a://;\
                 endpoint=s3.amazonaws.com;key_id=AKDEV;refresh_info=redacted;\
                 region=ap-south-1;secret=redacted;session_token=redacted"
            ],
            vec![
                "e",
                "s3",
                "credential_chain",
                "['s3://', 's3n://', 's3a://']",
                "name=e;type=s3;provider=credential_chain;serializable=true;scope=s3://,s3n://,s3a://;\
                 endpoint=s3.amazonaws.com;key_id=AKENV;region=eu-central-1;secret=redacted;session_token=redacted"
            ],
            vec![
                "g",
                "gcs",
                "credential_chain",
                "['gcs://', 'gs://']",
                "name=g;type=gcs;provider=credential_chain;serializable=true;scope=gcs://,gs://;\
                 endpoint=storage.googleapis.com;region=eu-central-1;url_style=path"
            ],
            vec![
                "n",
                "s3",
                "none",
                "['s3://open']",
                "name=n;type=s3;provider=none;serializable=true;scope=s3://open;"
            ],
            vec![
                "o",
                "s3",
                "credential_chain",
                "['s3://', 's3n://', 's3a://']",
                "name=o;type=s3;provider=credential_chain;serializable=true;scope=s3://,s3n://,s3a://;\
                 endpoint=localhost:1;key_id=given;region=us-east-2;secret=redacted;session_token=redacted;url_style=path;\
                 use_ssl=false"
            ],
            vec![
                "r",
                "r2",
                "credential_chain",
                "['r2://']",
                "name=r;type=r2;provider=credential_chain;serializable=true;scope=r2://;\
                 endpoint=acc.r2.cloudflarestorage.com;key_id=AKENV;region=eu-central-1;secret=redacted;\
                 session_token=redacted;url_style=path"
            ],
        ]
    );

    // the errors of C++
    assert!(
        error(
            &mut connection,
            "CREATE SECRET x (TYPE s3, PROVIDER credential_chain, CHAIN 'sts')"
        )
        .starts_with("Invalid Configuration Error: Chain value 'STS' is only supported with an ASSUME_ROLE_ARN")
    );
    assert_eq!(
        error(
            &mut connection,
            "CREATE SECRET x (TYPE s3, PROVIDER credential_chain, CHAIN 'config', PROFILE 'nope')"
        ),
        format!(
            "Invalid Configuration Error: Secret Validation Failure: no profile 'nope' found in config file \
             {}/.aws/config",
            home.path()
        )
    );
    assert_eq!(
        error(
            &mut connection,
            "CREATE SECRET x (TYPE s3, PROVIDER credential_chain, CHAIN 'sso')"
        ),
        "Invalid Configuration Error: Secret Validation Failure: during `generate` using the following:\nProfile: \
         'default'\nCredential Chain: 'sso'\n"
    );
    assert_eq!(
        error(
            &mut connection,
            "CREATE SECRET x (TYPE s3, PROVIDER credential_chain, VALIDATION 'x')"
        ),
        "Invalid Input Error: Unknown AWS validation mode: `x`"
    );
    assert_eq!(
        error(&mut connection, "CREATE SECRET x (TYPE s3, PROVIDER none, KEY_ID 'k')"),
        "Binder Error: Unknown parameter \"key_id\" for secret type \"s3\" with provider \"none\""
    );
    connection.query("SET enable_external_access = false").unwrap();
    assert_eq!(
        error(&mut connection, "CREATE SECRET x (TYPE s3, PROVIDER credential_chain)"),
        "Permission Error: The credential_chain provider cannot be used when external access is disabled \
         (enable_external_access)"
    );
}

#[test]
fn load_aws_credentials_is_gone() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    for call in [
        "CALL load_aws_credentials()",
        "CALL load_aws_credentials('profile', set_region = false, redact_secret = true)",
    ] {
        let message = error(&mut connection, call);
        assert!(
            message.starts_with("Invalid Input Error: load_aws_credentials is no longer supported."),
            "{message}"
        );
    }
}

#[test]
fn default_secrets_after_load_aws() {
    let _guard = ONE_AT_A_TIME.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let home = Home::new("default");
    home.use_environment(&[
        ("AWS_ACCESS_KEY_ID", "AKDEFAULT"),
        ("AWS_SECRET_ACCESS_KEY", "default-secret"),
        ("AWS_REGION", "eu-west-2"),
    ]);
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("SET allow_persistent_secrets = false").unwrap();
    // not there before LOAD aws
    assert!(rows(&mut connection, "SELECT name FROM pintaildb_secrets()").is_empty());
    connection.query("LOAD aws").unwrap();
    assert_eq!(
        rows(
            &mut connection,
            "SELECT name, type, provider, storage FROM pintaildb_secrets() WHERE storage = 'aws_default' ORDER BY name"
        ),
        vec![
            vec!["__aws_default", "aws", "lazy", "aws_default"],
            vec!["__aws_default_s3", "s3", "lazy", "aws_default"],
        ]
    );
    assert_eq!(
        rows(
            &mut connection,
            "SELECT name, storage FROM which_secret('s3://bucket/file.csv', 's3')"
        ),
        vec![vec!["__aws_default_s3", "aws_default"]]
    );
    assert_eq!(
        rows(
            &mut connection,
            "SELECT name, provider, secret_string FROM pintaildb_secrets() WHERE storage = \
             'aws_default' ORDER BY name"
        ),
        vec![
            vec![
                "__aws_default",
                "credential_chain",
                "name=__aws_default;type=aws;provider=credential_chain;serializable=true;scope=;key_id=AKDEFAULT;\
                 region=eu-west-2;secret=redacted;session_token=redacted"
            ],
            vec![
                "__aws_default_s3",
                "credential_chain",
                "name=__aws_default_s3;type=s3;provider=credential_chain;serializable=true;scope=s3://,s3n://,s3a://;\
                 key_id=AKDEFAULT;refresh_info=redacted;region=eu-west-2;\
                 secret=redacted;session_token=redacted"
            ],
        ]
    );
    // an explicit secret wins, even with a catch-all scope; the settings switch it off
    connection
        .query("CREATE SECRET explicit (TYPE s3, KEY_ID 'a', SECRET 'b', SCOPE '')")
        .unwrap();
    assert_eq!(
        rows(
            &mut connection,
            "SELECT name FROM which_secret('s3://bucket/file.csv', 's3')"
        ),
        vec![vec!["explicit"]]
    );
    connection
        .query("DROP SECRET explicit; SET s3_endpoint = 'localhost:9000'")
        .unwrap();
    assert!(
        rows(
            &mut connection,
            "SELECT name FROM which_secret('s3://bucket/file.csv', 's3')"
        )
        .is_empty()
    );
    connection
        .query("SET s3_endpoint = ''; SET aws_default_credentials = false")
        .unwrap();
    assert!(rows(&mut connection, "SELECT name FROM which_secret('', 'aws')").is_empty());
    connection.query("RESET aws_default_credentials").unwrap();
    assert_eq!(
        error(
            &mut connection,
            "CREATE SECRET other IN aws_default (TYPE s3, PROVIDER none)"
        ),
        "Invalid Input Error: Secrets cannot be created in the 'aws_default' secret storage"
    );
    // dropping one drops both
    connection.query("DROP SECRET __aws_default_s3").unwrap();
    assert!(
        rows(
            &mut connection,
            "SELECT name FROM pintaildb_secrets() WHERE storage = 'aws_default'"
        )
        .is_empty()
    );
    assert!(rows(&mut connection, "SELECT name FROM which_secret('', 'aws')").is_empty());
}

#[test]
fn refreshes_a_secret_s3_refuses() {
    let _guard = ONE_AT_A_TIME.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let home = Home::new("refresh");
    // the credentials credential_process gives are those of the file it prints
    let keys = home.write(
        "keys.json",
        r#"{"Version": 1, "AccessKeyId": "old", "SecretAccessKey": "old-secret"}"#,
    );
    home.write(".aws/config", &format!("[default]\ncredential_process = cat {keys}\n"));
    home.use_environment(&[]);
    let server = TestServer::start();
    server.put("bucket/a.csv", b"i\n1\n2\n".to_vec());
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "new".into(),
        secret: "new-secret".into(),
        region: "eu-west-1".into(),
    });
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("SET allow_persistent_secrets = false").unwrap();
    let port = server.port;
    let create = |refresh: &str| {
        format!(
            "CREATE OR REPLACE SECRET s (TYPE s3, PROVIDER credential_chain, CHAIN 'process', REGION 'eu-west-1', \
             ENDPOINT '127.0.0.1:{port}', USE_SSL false, URL_STYLE 'path'{refresh})"
        )
    };
    // without REFRESH, the refused credentials are an error
    connection.query(&create("")).unwrap();
    home.write(
        "keys.json",
        r#"{"Version": 1, "AccessKeyId": "new", "SecretAccessKey": "new-secret"}"#,
    );
    let message = error(&mut connection, "SELECT sum(i) FROM 's3://bucket/a.csv'");
    assert!(message.contains("403"), "{message}");

    // with it, the secret is made again from its options, and the request sent again
    home.write(
        "keys.json",
        r#"{"Version": 1, "AccessKeyId": "old", "SecretAccessKey": "old-secret"}"#,
    );
    connection.query(&create(", REFRESH 'auto'")).unwrap();
    home.write(
        "keys.json",
        r#"{"Version": 1, "AccessKeyId": "new", "SecretAccessKey": "new-secret"}"#,
    );
    assert_eq!(
        rows(&mut connection, "SELECT sum(i) FROM 's3://bucket/a.csv'"),
        vec![vec!["3"]]
    );
    assert_eq!(
        rows(
            &mut connection,
            "SELECT secret_string LIKE '%key_id=new;%' FROM pintaildb_secrets() WHERE name = 's'"
        ),
        vec![vec!["true"]]
    );

    // switched off, nothing is refreshed
    home.write(
        "keys.json",
        r#"{"Version": 1, "AccessKeyId": "old", "SecretAccessKey": "old-secret"}"#,
    );
    connection.query(&create(", REFRESH 'auto'")).unwrap();
    home.write(
        "keys.json",
        r#"{"Version": 1, "AccessKeyId": "new", "SecretAccessKey": "new-secret"}"#,
    );
    connection
        .query("SET httpfs_enable_credential_refresh = false")
        .unwrap();
    assert!(error(&mut connection, "SELECT sum(i) FROM 's3://bucket/a.csv'").contains("403"));

    // a refresh that fails says which secret
    connection.query("RESET httpfs_enable_credential_refresh").unwrap();
    home.write(
        "keys.json",
        r#"{"Version": 1, "AccessKeyId": "old", "SecretAccessKey": "old-secret"}"#,
    );
    connection.query(&create(", REFRESH 'auto'")).unwrap();
    std::fs::remove_file(&keys).unwrap();
    let message = error(&mut connection, "SELECT sum(i) FROM 's3://bucket/a.csv'");
    assert!(
        message.starts_with(
            "Invalid Configuration Error: Exception thrown while trying to refresh secret \"s\". To fix this, please \
             recreate or remove the secret and try again. Error: 'Invalid Configuration Error: Secret Validation \
             Failure: during `generate`"
        ),
        "{message}"
    );
}

/// The token of a single sign-on, and the body and signature of a request for a role's keys, are not sent to another
/// server that a redirect names.
#[test]
fn a_redirect_to_another_server_gets_no_sign_in_token() {
    let (server, other) = (TestServer::start(), TestServer::start());
    other.put("keys", b"{}".to_vec());
    let redirects = &server.behaviour.redirects;
    redirects.lock().unwrap().insert("/keys".into(), other.url("keys"));
    let url = server.url("keys");
    let answer = pintaildb_aws::http_get(&url, &[("x-amz-sso_bearer_token", "the-token")], 5).unwrap();
    assert_eq!(answer, (200, b"{}".to_vec()));
    let sent = |server: &TestServer| {
        let requests = std::mem::take(&mut *server.behaviour.requests.lock().unwrap());
        let mut headers = requests.iter().flat_map(|(_, headers)| headers);
        (requests.len(), headers.any(|(_, value)| value.contains("the-token")))
    };
    assert_eq!((sent(&server), sent(&other)), ((1, true), (1, false)));
    let form = [("WebIdentityToken", "the-token".to_string())];
    let refused = pintaildb_aws::http_post_form(&url, &form, None, 5).unwrap_err();
    assert!(refused.starts_with("Refused redirect to another server"), "{refused}");
    assert_eq!(sent(&other).0, 0);
}
