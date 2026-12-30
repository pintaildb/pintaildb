//! A database whose clients may not bring credentials for remote files ([`Database::refuse_client_credentials`], which
//! `pintaildb-server` calls): each way in is refused, and what is stored or in the environment of the process is neither
//! used nor shown. The same statements run on an embedded database, where nothing changes.

use pintaildb::{Connection, Database, ErrorKind};
use pintaildb_httpfs::test_server::{S3Credentials, TestServer};
use std::path::PathBuf;

fn text(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    let value = result.value(0, 0);
    if value.is_null() {
        return "NULL".into();
    }
    value.try_to_string().unwrap()
}

/// The message of the refusal of `sql`.
fn refused(connection: &mut Connection, sql: &str) -> String {
    let error = connection.query(sql).err().unwrap_or_else(|| panic!("{sql} ran"));
    assert_eq!(error.kind, ErrorKind::Permission, "{sql}: {error}");
    assert!(error.message.contains("takes no credentials"), "{sql}: {error}");
    error.message
}

fn server() -> (Database, Connection) {
    let database = Database::open_in_memory().unwrap();
    database.refuse_client_credentials();
    let connection = database.connect().unwrap();
    (database, connection)
}

fn embedded() -> (Database, Connection) {
    let database = Database::open_in_memory().unwrap();
    let connection = database.connect().unwrap();
    (database, connection)
}

/// A store with `private/t.csv`, for who signs, and one with `public/t.csv`, for everyone.
fn stores() -> (TestServer, TestServer) {
    let (private, public) = (TestServer::start(), TestServer::start());
    private.put("private/t.csv", b"i\n1\n2\n".to_vec());
    *private.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "the-secret-key".into(),
        region: "eu-west-1".into(),
    });
    public.put("public/t.csv", b"i\n1\n2\n".to_vec());
    (private, public)
}

fn reach(store: &TestServer) -> String {
    format!(
        "SET s3_endpoint = '127.0.0.1:{}'; SET s3_use_ssl = false; SET s3_url_style = 'path'; \
         SET s3_region = 'eu-west-1'",
        store.port
    )
}

const SECRETS: [&str; 9] = [
    "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'the-secret-key')",
    "CREATE OR REPLACE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'the-secret-key')",
    "CREATE TEMPORARY SECRET IF NOT EXISTS s (TYPE s3, KEY_ID 'key', SECRET 'the-secret-key')",
    "CREATE PERSISTENT SECRET s (TYPE s3, KEY_ID 'key', SECRET 'the-secret-key')",
    "CREATE SECRET s IN connection (TYPE s3, KEY_ID 'key', SECRET 'the-secret-key')",
    "CREATE SECRET s (TYPE s3, PROVIDER credential_chain)",
    "CREATE SECRET s (TYPE http, BEARER_TOKEN 'the-secret-key')",
    "CREATE SECRET s (TYPE azure, PROVIDER credential_chain)",
    "CREATE SECRET s (TYPE gcs, BEARER_TOKEN 'the-secret-key')",
];

const SETTINGS: [&str; 13] = [
    "SET s3_access_key_id = 'the-secret-key'",
    "SET GLOBAL s3_secret_access_key = 'the-secret-key'",
    "SET SESSION S3_SESSION_TOKEN = 'the-secret-key'",
    "PRAGMA s3_secret_access_key = 'the-secret-key'",
    "SET extra_http_headers = MAP {'Authorization': 'the-secret-key'}",
    "SET http_proxy_username = 'the-secret-key'",
    "SET http_proxy_password = 'the-secret-key'",
    "SET http_proxy = 'http://me:the-secret-key@proxy:3128'",
    "SET azure_http_proxy = 'me:the-secret-key@proxy:3128'",
    "SET azure_storage_connection_string = 'AccountName=a;AccountKey=the-secret-key'",
    "SET azure_credential_chain = 'managed_identity'",
    "SET azure_proxy_user_name = 'the-secret-key'",
    "SET azure_proxy_password = 'the-secret-key'",
];

#[test]
fn statements_with_credentials_are_refused() {
    let (_database, mut connection) = server();
    let drops = ["DROP SECRET s", "DROP SECRET IF EXISTS s", "DROP PERSISTENT SECRET s"];
    for sql in SECRETS.iter().chain(&SETTINGS).chain(&drops) {
        let message = refused(&mut connection, sql);
        assert!(!message.contains("the-secret-key"), "{message}");
        // after another statement, prepared as SQL and by the API, and in a transaction
        refused(&mut connection, &format!("SELECT 1; {sql}"));
        refused(&mut connection, &format!("BEGIN; {sql}"));
        connection.query("ROLLBACK").unwrap();
        let prepared = match connection.prepare(sql) {
            Ok(statement) => connection.execute(&statement, &[]).map(drop),
            Err(error) => Err(error),
        };
        assert_eq!(prepared.unwrap_err().kind, ErrorKind::Permission, "{sql}");
    }
    assert_eq!(text(&mut connection, "SELECT count(*) FROM pintaildb_secrets()"), "0");
    // another connection of the database, and what says where files are and not who asks
    for sql in [
        "SET http_proxy = 'http://proxy:3128'",
        "SET s3_region = 'eu-west-1'",
        "SET azure_account_name = 'a'",
        "RESET s3_secret_access_key",
        "RESET extra_http_headers",
    ] {
        connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
}

#[test]
fn an_embedded_database_takes_credentials() {
    let (_database, mut connection) = embedded();
    connection.query("SET allow_persistent_secrets = false").unwrap();
    connection.query(SECRETS[0]).unwrap();
    connection.query("DROP SECRET s").unwrap();
    for sql in SETTINGS {
        connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
}

#[test]
fn urls_with_credentials_are_refused() {
    let (_private, public) = stores();
    let (_database, mut connection) = server();
    let web = public.url("public/t.csv");
    assert_eq!(text(&mut connection, &format!("SELECT sum(i) FROM '{web}'")), "3");
    for url in [
        web.replace("http://", "http://me:pw@"),
        format!("{web}?X-Amz-Credential=key&X-Amz-Signature=abc"),
        format!("{web}?sv=2024-11-04&sig=abc"),
        format!("{web}?access_token=abc"),
    ] {
        refused(&mut connection, &format!("SELECT * FROM read_csv('{url}')"));
        refused(&mut connection, &format!("SELECT * FROM read_csv(['{web}', '{url}'])"));
    }
    // what a server of web files does with any other parameter is its own
    let other = format!("SELECT sum(i) FROM read_csv('{web}?version=2')");
    assert_eq!(text(&mut connection, &other), "3");
    // Azure's SAS, where it would end in the URL of the account
    refused(
        &mut connection,
        "SELECT * FROM read_csv('az://a.blob.core.windows.net?sv=2024&sig=abc/c/x.csv')",
    );
    connection.query("SET azure_account_name = 'a'").unwrap();
    connection
        .query("SET azure_endpoint = 'blob.core.windows.net/c/x.csv?sv=2024&sig=abc&x='")
        .unwrap();
    refused(&mut connection, "SELECT * FROM read_csv('az://c/x.csv')");
    // the parameters of S3 URLs: the keys are refused, and the rest still work
    connection.query(&reach(&public)).unwrap();
    connection
        .query("SET s3_enable_deprecated_url_parameters = true")
        .unwrap();
    let region = "SELECT sum(i) FROM read_csv('s3://public/t.csv?s3_region=eu-west-1')";
    assert_eq!(text(&mut connection, region), "3");
    for name in [
        "s3_access_key_id",
        "s3_secret_access_key",
        "s3_session_token",
        "s3_sse_c_key",
    ] {
        refused(
            &mut connection,
            &format!("SELECT * FROM read_csv('s3://public/t.csv?{name}=abc')"),
        );
    }
}

/// A folder of a test, removed with it.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("pintaildb-credentials-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn stored_secrets_are_not_used() {
    let (private, _public) = stores();
    let folder = Folder::new("stored");
    let directory = format!("SET secret_directory = '{}'", folder.0.display());
    let read = "SELECT sum(i) FROM 's3://private/t.csv'";
    {
        let (_database, mut connection) = embedded();
        connection.query(&directory).unwrap();
        connection
            .query("CREATE PERSISTENT SECRET s (TYPE s3, KEY_ID 'key', SECRET 'the-secret-key', REGION 'eu-west-1')")
            .unwrap();
    }
    // as another embedded database finds it
    let (_database, mut connection) = embedded();
    connection.query(&directory).unwrap();
    connection.query(&reach(&private)).unwrap();
    assert_eq!(text(&mut connection, read), "3");
    let (_database, mut connection) = server();
    connection.query(&directory).unwrap();
    connection.query(&reach(&private)).unwrap();
    assert_eq!(text(&mut connection, "SELECT count(*) FROM pintaildb_secrets()"), "0");
    let which = "SELECT count(*) FROM which_secret('s3://private/t.csv', 's3')";
    assert_eq!(text(&mut connection, which), "0");
    let error = connection.query(read).unwrap_err().to_string();
    assert!(error.contains("403"), "{error}");
    refused(&mut connection, "DROP PERSISTENT SECRET s");
    assert_eq!(std::fs::read_dir(&folder.0).unwrap().count(), 1, "it is still there");
}

/// The `Authorization` headers `store` got since the last call, of at least one request.
fn authorizations(store: &TestServer) -> Vec<String> {
    let requests = std::mem::take(&mut *store.behaviour.requests.lock().unwrap());
    assert!(!requests.is_empty());
    let headers = requests.into_iter().flat_map(|(_, headers)| headers);
    headers
        .filter(|(name, _)| name == "authorization")
        .map(|(_, value)| value)
        .collect()
}

#[test]
fn a_stored_token_for_web_files_is_not_used() {
    let (_private, public) = stores();
    let folder = Folder::new("stored-token");
    let directory = format!("SET secret_directory = '{}'", folder.0.display());
    let read = format!("SELECT sum(i) FROM '{}'", public.url("public/t.csv"));
    let (_database, mut connection) = embedded();
    connection.query(&directory).unwrap();
    connection
        .query("CREATE PERSISTENT SECRET h (TYPE http, BEARER_TOKEN 'the-secret-key')")
        .unwrap();
    // as another embedded database finds it
    let (_database, mut connection) = embedded();
    connection.query(&directory).unwrap();
    assert_eq!(text(&mut connection, &read), "3");
    let sent = authorizations(&public);
    assert!(
        !sent.is_empty() && sent.iter().all(|value| value == "Bearer the-secret-key"),
        "{sent:?}"
    );
    let (_database, mut connection) = server();
    connection.query(&directory).unwrap();
    assert_eq!(text(&mut connection, &read), "3");
    assert_eq!(authorizations(&public), Vec::<String>::new());
}

/// With external access off, a remote file whose address is allowed needs the folder of the stored secrets too, or none
/// of them: the error says so.
#[test]
fn a_folder_of_secrets_out_of_reach() {
    let (_private, public) = stores();
    let folder = Folder::new("out-of-reach");
    let web = public.url("public/t.csv");
    let read = format!("SELECT sum(i) FROM '{web}'");
    let closed = format!(
        "SET secret_directory = '{}'; SET allowed_paths = ['{web}']; SET enable_external_access = false",
        folder.0.display()
    );
    let (_database, mut connection) = embedded();
    connection.query(&closed).unwrap();
    for sql in [read.as_str(), "SELECT count(*) FROM pintaildb_secrets()"] {
        let error = connection.query(sql).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Permission, "{error}");
        assert!(error.message.contains("Cannot access directory"), "{error}");
        assert!(
            error.message.contains("'SET allow_persistent_secrets=false'"),
            "{error}"
        );
    }
    // what it says to run helps, also now
    connection.query("SET allow_persistent_secrets=false").unwrap();
    assert_eq!(text(&mut connection, &read), "3");
    // with the folder allowed they are used, and SQL can read their files
    let (_database, mut connection) = embedded();
    std::fs::write(folder.0.join("s.pintaildb_secret"), "the-secret-key").unwrap();
    let directory = format!("'{}'", folder.0.display());
    connection
        .query(&closed.replace(
            "SET allowed_paths",
            &format!("SET allowed_directories = [{directory}]; SET allowed_paths"),
        ))
        .unwrap();
    let content = format!(
        "SELECT content FROM read_text('{}/s.pintaildb_secret')",
        folder.0.display()
    );
    assert_eq!(text(&mut connection, &content), "the-secret-key");
    std::fs::remove_file(folder.0.join("s.pintaildb_secret")).unwrap();
    assert_eq!(text(&mut connection, &read), "3");
    // a server uses no stored secrets
    let (_database, mut connection) = server();
    connection.query(&closed).unwrap();
    assert_eq!(text(&mut connection, &read), "3");
}

const CHILD: &str = "PINTAILDB_TEST_CREDENTIALS_CHILD";

/// Runs the test `name` of this program again, in a process with the variables of `environment`.
fn in_a_process_with(name: &str, environment: &[(&str, &str)]) {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact", "--nocapture"])
        .env(CHILD, "1")
        .envs(environment.iter().copied())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn keys_of_the_environment_are_not_used_nor_shown() {
    if std::env::var_os(CHILD).is_none() {
        return in_a_process_with(
            "keys_of_the_environment_are_not_used_nor_shown",
            &[
                ("AWS_ACCESS_KEY_ID", "key"),
                ("AWS_SECRET_ACCESS_KEY", "the-secret-key"),
                ("AWS_EC2_METADATA_DISABLED", "true"),
            ],
        );
    }
    let (private, public) = stores();
    let read = "SELECT sum(i) FROM 's3://private/t.csv'";
    let shown = "SELECT count(*) FROM pintaildb_settings() WHERE value LIKE '%the-secret-key%'";
    // an embedded database uses them, with and without the settings of httpfs
    let (_database, mut connection) = embedded();
    connection.query(&reach(&private)).unwrap();
    assert_eq!(text(&mut connection, read), "3");
    assert_eq!(text(&mut connection, shown), "1");
    // also one that is closed as a server's is
    let (_database, mut connection) = embedded();
    connection
        .query("SET enable_external_access = false; SET allowed_configs = ['schema']; SET lock_configuration = true")
        .unwrap();
    connection.query("LOAD httpfs").unwrap();
    assert_eq!(text(&mut connection, shown), "1");
    for load in ["SELECT 1", "LOAD httpfs", "LOAD aws"] {
        let (_database, mut connection) = server();
        connection.query(load).unwrap();
        connection.query(&reach(&private)).unwrap();
        let error = connection.query(read).unwrap_err().to_string();
        assert!(error.contains("403"), "{load}: {error}");
        assert_eq!(text(&mut connection, shown), "0", "{load}");
        for name in ["s3_access_key_id", "s3_secret_access_key", "s3_session_token"] {
            let current = format!("SELECT current_setting('{name}')");
            assert_eq!(text(&mut connection, &current), "NULL", "{load}");
        }
        connection.query("RESET s3_secret_access_key").unwrap();
        assert_eq!(text(&mut connection, shown), "0", "{load}");
        connection.query(&reach(&public)).unwrap();
        assert_eq!(text(&mut connection, "SELECT sum(i) FROM 's3://public/t.csv'"), "3");
    }
}

#[test]
fn the_password_of_the_machines_proxy_is_not_shown() {
    if std::env::var_os(CHILD).is_none() {
        return in_a_process_with(
            "the_password_of_the_machines_proxy_is_not_shown",
            &[("HTTP_PROXY", "http://me:the-secret-key@127.0.0.1:1")],
        );
    }
    let shown = "SELECT count(*) FROM pintaildb_settings() WHERE value LIKE '%the-secret-key%'";
    let (_database, mut connection) = embedded();
    connection.query("LOAD azure").unwrap();
    assert_eq!(text(&mut connection, shown), "2");
    let (_database, mut connection) = server();
    connection.query("LOAD azure").unwrap();
    assert_eq!(text(&mut connection, shown), "0");
    assert_eq!(
        text(&mut connection, "SELECT current_setting('http_proxy')"),
        "http://127.0.0.1:1"
    );
    // it is used all the same: Azure is asked through it, with and without the settings
    let read = "SELECT * FROM read_csv('az://a.blob.core.windows.net/c/x.csv')";
    let error = connection.query(read).unwrap_err().to_string();
    assert!(!error.contains("the-secret-key"), "{error}");
}
