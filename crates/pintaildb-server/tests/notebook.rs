//! The notebook of `[notebook]`: the server's users log in with their passwords, a kernel runs on the database the
//! server shares with its Postgres clients (and its sandbox), failed logins count towards the lockout, and logins go
//! to the audit log.

use pintaildb_server::config::{Audit, Config, Limits, Tls, User, to_hex};
use pintaildb_server::{Server, hash_password};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_postgres::NoTls;
use tokio_rustls::{TlsConnector, rustls};

fn user(name: &str, password: &str, databases: &[&str]) -> User {
    let (salt, salted) = hash_password(password);
    User {
        name: name.into(),
        salt: to_hex(&salt),
        salted_password: to_hex(&salted),
        databases: databases.iter().map(|d| d.to_string()).collect(),
    }
}

fn temp_dir(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pintail-server-notebook-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config(dir: &Path) -> Config {
    let toml = format!(
        "listen = \"127.0.0.1:0\"\nplaintext = true\ndata_dir = {:?}\n[notebook]\nlisten = \"127.0.0.1:0\"\ndir = {:?}\n",
        dir.join("data"),
        dir.join("notebooks")
    );
    let mut config: Config = toml::from_str(&toml).unwrap();
    config.users = vec![
        user("alice", "wonderland", &["sales"]),
        user("bob", "builder", &["sales", "hr"]),
    ];
    config.limits = Limits {
        max_failed_logins: 3,
        ..Limits::default()
    };
    config.audit = Some(toml::from_str::<Audit>(&format!("path = {:?}", dir.join("audit.jsonl"))).unwrap());
    config
}

struct Answer {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Answer {
    fn header(&self, name: &str) -> &str {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map_or("", |(_, v)| v.as_str())
    }
    fn cookie(&self) -> String {
        self.header("set-cookie").split(';').next().unwrap().to_string()
    }
}

async fn send(address: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Answer {
    let stream = TcpStream::connect(address).await.unwrap();
    send_on(stream, method, path, headers, body).await
}

/// Sends a request on `stream`, a TCP or TLS connection, and reads its answer.
async fn send_on(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Answer {
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: notebook\r\nConnection: close\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap()[9..12].parse().unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(": "))
        .map(|(k, v)| (k.to_ascii_lowercase(), v.to_string()))
        .collect();
    Answer {
        status,
        headers,
        body: String::from_utf8_lossy(&raw[split + 4..]).to_string(),
    }
}

const FORM: (&str, &str) = ("Content-Type", "application/x-www-form-urlencoded");

async fn log_in(address: SocketAddr, user: &str, password: &str) -> Answer {
    send(
        address,
        "POST",
        "/login",
        &[FORM],
        &format!("user={user}&password={password}"),
    )
    .await
}

async fn run(address: SocketAddr, cookie: &str, sql: &str) -> Answer {
    send(
        address,
        "POST",
        "/api/run",
        &[("Cookie", cookie), ("Content-Type", "application/json")],
        &serde_json::json!({ "sql": sql, "rows": 10 }).to_string(),
    )
    .await
}

#[tokio::test]
async fn the_servers_users_log_in_to_the_notebook() {
    let dir = temp_dir("users");
    let config = config(&dir);
    config.check().unwrap();
    let postgres = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let postgres_address = postgres.local_addr().unwrap();
    let notebook = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = notebook.local_addr().unwrap();
    let server: Arc<Server> = Server::new(config).unwrap();
    tokio::spawn(server.clone().serve(postgres));
    tokio::spawn(pintaildb_server::notebook::serve(server.clone(), notebook));

    // the password of the server's user, as psql takes it
    assert_eq!(log_in(address, "alice", "nope").await.status, 401);
    let alice = log_in(address, "alice", "wonderland").await;
    assert_eq!(alice.status, 303, "{}", alice.body);
    let alice = alice.cookie();
    let info = send(address, "GET", "/api/info", &[("Cookie", &alice)], "").await;
    assert_eq!(info.status, 200, "{}", info.body);
    let info: serde_json::Value = serde_json::from_str(&info.body).unwrap();
    assert_eq!(info["database"], "sales");
    assert_eq!(info["shared"]["user"], "alice");

    // a table the notebook makes, a Postgres client of the same database reads
    let made = run(address, &alice, "CREATE TABLE notes AS SELECT 42 AS answer").await;
    assert_eq!(made.status, 200, "{}", made.body);
    let (client, connection) = tokio_postgres::connect(
        &format!(
            "host=127.0.0.1 port={} user=alice password=wonderland dbname=sales",
            postgres_address.port()
        ),
        NoTls,
    )
    .await
    .unwrap();
    tokio::spawn(connection);
    let row = client.query_one("SELECT answer FROM notes", &[]).await.unwrap();
    assert_eq!(row.get::<_, i32>(0), 42);

    // the server's sandbox holds for the notebook too
    let outside = run(address, &alice, "SELECT * FROM read_text('/etc/hosts')").await;
    assert_eq!(outside.status, 400);
    assert!(outside.body.contains("disabled by configuration"), "{}", outside.body);

    // nor does it take credentials, as SQL or as a connection
    for sql in [
        "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'hidden')",
        "SELECT 1; CREATE PERSISTENT SECRET s (TYPE s3, KEY_ID 'key', SECRET 'hidden')",
        "DROP SECRET IF EXISTS s",
        "SET s3_secret_access_key = 'hidden'",
    ] {
        let answer = run(address, &alice, sql).await;
        assert_eq!(answer.status, 400, "{sql}: {}", answer.body);
        assert!(answer.body.contains("takes no credentials"), "{sql}: {}", answer.body);
    }
    let json = [("Cookie", alice.as_str()), ("Content-Type", "application/json")];
    let new = serde_json::json!({
        "name": "s", "type": "s3", "provider": "config", "options": { "key_id": "key", "secret": "hidden" },
    });
    let made = send(address, "POST", "/api/connections", &json, &new.to_string()).await;
    assert_eq!(made.status, 403, "{}", made.body);

    // bob picks one of his databases
    let bob = log_in(address, "bob", "builder").await.cookie();
    assert_eq!(
        send(address, "GET", "/", &[("Cookie", &bob)], "")
            .await
            .header("location"),
        "/choose"
    );
    let chosen = send(address, "GET", "/choose", &[("Cookie", &bob)], "").await;
    assert!(
        chosen.body.contains("value=\"hr\"") && chosen.body.contains("value=\"sales\""),
        "{}",
        chosen.body
    );
    send(address, "POST", "/use", &[("Cookie", &bob), FORM], "database=hr").await;
    let hr = run(address, &bob, "SELECT * FROM notes").await;
    assert_ne!(hr.status, 200, "hr has no table notes: {}", hr.body);

    // three wrong passwords from an address, and even the right one is refused
    for _ in 0..3 {
        log_in(address, "bob", "wrong").await;
    }
    let locked = log_in(address, "bob", "builder").await;
    assert_eq!(locked.status, 401);
    assert!(locked.body.contains("Too many failed logins"), "{}", locked.body);

    // the logins are in the audit log
    let audit = std::fs::read_to_string(dir.join("audit.jsonl")).unwrap();
    assert!(
        audit.lines().any(|l| l.contains("\"notebook\"") && l.contains("alice")),
        "{audit}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/tls").join(name)
}

/// A TLS client that trusts the test CA and offers the ALPN protocols `alpn`.
fn tls_client(alpn: &[&str]) -> TlsConnector {
    let mut roots = rustls::RootCertStore::empty();
    for certificate in rustls_pki_types::pem::PemObject::pem_file_iter(fixture("ca.crt")).unwrap() {
        roots.add(certificate.unwrap()).unwrap();
    }
    #[allow(
        deprecated,
        reason = "ring is the provider the build has; rustls advises against it for lack of post-quantum keys"
    )]
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|protocol| protocol.as_bytes().to_vec()).collect();
    TlsConnector::from(Arc::new(config))
}

/// Connects with TLS to `address`; gives the stream and the ALPN protocol the server chose.
async fn connect_tls(
    address: SocketAddr,
    alpn: &[&str],
) -> std::io::Result<(tokio_rustls::client::TlsStream<TcpStream>, Option<String>)> {
    let socket = TcpStream::connect(address).await?;
    let name = rustls_pki_types::ServerName::try_from("localhost").unwrap();
    let stream = tls_client(alpn).connect(name, socket).await?;
    let protocol = stream.get_ref().1.alpn_protocol();
    let protocol = protocol.map(|protocol| String::from_utf8_lossy(protocol).into_owned());
    Ok((stream, protocol))
}

/// Browsers offer `h2` and `http/1.1` in the TLS handshake, which the notebook's listener refused while it had the
/// ALPN protocol of the Postgres listener.
#[tokio::test]
async fn a_browser_opens_the_notebook_over_tls() {
    const BROWSER: &[&str] = &["h2", "http/1.1"];
    let dir = temp_dir("tls");
    let mut config = config(&dir);
    config.plaintext = false;
    config.tls = Some(Tls {
        cert: fixture("server.crt"),
        key: fixture("server.key"),
    });
    config.check().unwrap();
    let postgres = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let postgres_address = postgres.local_addr().unwrap();
    let notebook = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = notebook.local_addr().unwrap();
    let server: Arc<Server> = Server::new(config).unwrap();
    tokio::spawn(server.clone().serve(postgres));
    tokio::spawn(pintaildb_server::notebook::serve(server.clone(), notebook));

    let (stream, protocol) = connect_tls(address, BROWSER).await.unwrap();
    assert_eq!(protocol.as_deref(), Some("http/1.1"));
    let form = "user=alice&password=wonderland";
    let alice = send_on(stream, "POST", "/login", &[FORM], form).await;
    assert_eq!(alice.status, 303, "{}", alice.body);
    assert!(alice.header("set-cookie").contains("Secure"), "{:?}", alice.headers);
    let cookie = alice.cookie();

    let (stream, _) = connect_tls(address, BROWSER).await.unwrap();
    let headers = [
        ("Cookie", cookie.as_str()),
        ("Origin", "https://notebook"),
        ("Content-Type", "application/json"),
    ];
    let query = serde_json::json!({ "sql": "SELECT concat('read ', 'over TLS') AS answer", "rows": 10 }).to_string();
    let answer = send_on(stream, "POST", "/api/run", &headers, &query).await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    // the rows come as Arrow, which keeps the text as it is
    assert!(answer.body.contains("read over TLS"), "{}", answer.body);

    // a client that offers no protocol still connects
    let (stream, protocol) = connect_tls(address, &[]).await.unwrap();
    assert_eq!(protocol, None);
    assert_eq!(send_on(stream, "GET", "/", &[], "").await.status, 303);

    // the Postgres listener keeps its own protocol (`sslnegotiation=direct`), and takes no browser
    let (_, protocol) = connect_tls(postgres_address, &["postgresql"]).await.unwrap();
    assert_eq!(protocol.as_deref(), Some("postgresql"));
    assert!(connect_tls(postgres_address, BROWSER).await.is_err());
    let _ = std::fs::remove_dir_all(&dir);
}
