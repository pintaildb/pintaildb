//! The notebook server over real HTTP: the web app's files, the token on `/api`, and the `Host` check.

use pintaildb::Database;
use pintaildb_notebook::server::Server;
use pintaildb_notebook::{App, LOCAL, serve};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const TOKEN: &str = "0123456789abcdef";

async fn start() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Arc::new(App::new(Database::open_in_memory().unwrap(), ":memory:", TOKEN).unwrap());
    tokio::spawn(serve(app, listener, std::future::pending()));
    address
}

/// Sends a GET and returns the status code and the body.
async fn get(address: SocketAddr, path: &str, host: &str, token: Option<&str>) -> (u16, String) {
    send(address, "GET", path, host, token).await
}

/// Sends a request with no body and returns the status code and the body.
async fn send(address: SocketAddr, method: &str, path: &str, host: &str, token: Option<&str>) -> (u16, String) {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let request =
        format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\n{auth}Content-Length: 0\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    let status = response[9..12].parse().unwrap();
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (status, body)
}

#[tokio::test]
async fn the_page_is_served_without_a_token() {
    let address = start().await;
    let host = format!("127.0.0.1:{}", address.port());
    let (status, body) = get(address, "/", &host, None).await;
    assert_eq!(status, 200);
    assert!(body.contains("PintailDB Notebook"), "{body}");
    // a page of the app gets index.html too; a missing file doesn't
    assert_eq!(get(address, "/notebooks/a", &host, None).await.0, 200);
    assert_eq!(get(address, "/missing.js", &host, None).await.0, 404);
}

#[tokio::test]
async fn the_api_needs_the_token() {
    let address = start().await;
    let host = format!("localhost:{}", address.port());
    assert_eq!(get(address, "/api/info", &host, None).await.0, 401);
    assert_eq!(get(address, "/api/info", &host, Some("wrong")).await.0, 401);
    let (status, body) = get(address, "/api/info", &host, Some(TOKEN)).await;
    assert_eq!(status, 200, "{body}");
    let info: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(info["database"], ":memory:");
    assert_eq!(info["read_only"], false);
    assert!(!info["version"].as_str().unwrap().is_empty());
    assert_eq!(get(address, "/api/nothing", &host, Some(TOKEN)).await.0, 404);
}

#[tokio::test]
async fn other_hosts_are_refused() {
    let address = start().await;
    assert_eq!(get(address, "/", "evil.example", None).await.0, 403);
    assert_eq!(
        get(
            address,
            "/api/info",
            &format!("evil.example:{}", address.port()),
            Some(TOKEN)
        )
        .await
        .0,
        403
    );
}

/// A server in the background shares the database it is given, and lets go of it when it stops.
#[test]
fn a_background_server_lets_go_of_its_database() {
    let database = Arc::new(Database::open_in_memory().unwrap());
    let dir = std::env::temp_dir();
    let server = Server::on(database.clone(), None, Some(&dir), LOCAL, 0, false, None).unwrap();
    assert!(server.url().starts_with("http://127.0.0.1:"));
    assert!(Arc::strong_count(&database) > 1);
    assert!(!server.wait(std::time::Duration::ZERO));
    server.stop();
    assert!(server.wait(std::time::Duration::from_secs(20)));
    assert_eq!(Arc::strong_count(&database), 1);
    let refused = Server::on(database, Some("sales.db".into()), Some(&dir), LOCAL, 0, false, None);
    assert!(refused.is_err_and(|e| e.to_string().contains("not a notebook")));
}

/// The page stops the server it was given the token of, and nobody without the token does.
#[test]
fn the_page_stops_a_server_that_lets_it() {
    let server = Server::on(
        Arc::new(Database::open_in_memory().unwrap()),
        None,
        Some(&std::env::temp_dir()),
        LOCAL,
        0,
        false,
        None,
    )
    .unwrap();
    let (host, token) = server
        .url()
        .strip_prefix("http://")
        .unwrap()
        .split_once("/?token=")
        .unwrap();
    let address: SocketAddr = host.parse().unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let info = runtime.block_on(get(address, "/api/info", host, Some(token))).1;
    assert!(info.contains("\"can_stop\":true"), "{info}");
    assert_eq!(runtime.block_on(send(address, "POST", "/api/stop", host, None)).0, 401);
    assert_eq!(runtime.block_on(get(address, "/api/stop", host, Some(token))).0, 405);
    assert!(!server.wait(std::time::Duration::from_millis(200)));
    assert_eq!(
        runtime
            .block_on(send(address, "POST", "/api/stop", host, Some(token)))
            .0,
        202
    );
    assert!(server.wait(std::time::Duration::from_secs(20)));
}

/// An app that nobody said the page may stop (as with `--no-stop`) refuses, and goes on.
#[tokio::test]
async fn a_server_that_may_not_be_stopped_refuses() {
    let address = start().await;
    let host = format!("127.0.0.1:{}", address.port());
    let info = get(address, "/api/info", &host, Some(TOKEN)).await.1;
    assert!(info.contains("\"can_stop\":false"), "{info}");
    let (status, body) = send(address, "POST", "/api/stop", &host, Some(TOKEN)).await;
    assert_eq!(status, 403);
    assert!(body.contains("--no-stop"), "{body}");
    assert_eq!(get(address, "/api/info", &host, Some(TOKEN)).await.0, 200);
}

/// With a time to stop after, requests keep the server going, but not those the page sends by itself.
#[test]
fn a_server_nobody_uses_stops() {
    use std::time::{Duration, Instant};
    // long beside the 200 ms between requests, for a machine that is busy
    let after = Duration::from_secs(6);
    let start = || {
        let database = Arc::new(Database::open_in_memory().unwrap());
        // the page may not stop it, and it still ends by itself
        Server::on(database, None, Some(&std::env::temp_dir()), LOCAL, 0, true, Some(after)).unwrap()
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for (attended, header) in [(true, ""), (false, "X-PintailDB-Unattended: 1\r\n")] {
        let began = Instant::now();
        let server = start();
        let (host, token) = server
            .url()
            .strip_prefix("http://")
            .unwrap()
            .split_once("/?token=")
            .unwrap();
        let request = format!(
            "GET /api/info HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {token}\r\n{header}Connection: close\r\n\r\n"
        );
        let mut last = Instant::now();
        while last - began < after * 2 {
            let answer = runtime.block_on(async {
                let mut stream = TcpStream::connect(host).await.ok()?;
                stream.write_all(request.as_bytes()).await.ok()?;
                let mut answer = String::new();
                stream.read_to_string(&mut answer).await.ok()?;
                Some(answer)
            });
            let Some(answer) = answer.filter(|a| !a.is_empty()) else {
                break;
            };
            assert!(answer.contains("\"stop_after\":\"6 seconds\""), "{answer}");
            last = Instant::now();
            std::thread::sleep(Duration::from_millis(200));
        }
        assert_eq!(last - began >= after * 2, attended, "{:?}", last - began);
        assert!(server.wait(Duration::from_secs(20)));
        assert!(last.elapsed() >= after || !attended);
    }
}

/// Over ssh, the command says how to reach it from the computer the user sits at, on the port it has.
#[cfg(unix)]
#[test]
fn over_ssh_it_prints_the_tunnel() {
    use std::io::{BufRead, BufReader};
    let dir = std::env::temp_dir();
    let mut server = std::process::Command::new(env!("CARGO_BIN_EXE_pintaildb-notebook"))
        .args(["--no-browser", "--port", "0", "--dir"])
        .arg(&dir)
        .env("USER", "ana")
        .env("SSH_CONNECTION", "192.0.2.7 51034 192.0.2.10 22")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut printed = Vec::new();
    for line in BufReader::new(server.stdout.take().unwrap()).lines() {
        printed.push(line.unwrap());
        if printed.last().is_some_and(|l| l.trim_start().starts_with("ssh ")) {
            break;
        }
    }
    server.kill().unwrap();
    server.wait().unwrap();
    let url = printed
        .iter()
        .find_map(|l| l.trim().strip_prefix("http://127.0.0.1:"))
        .unwrap();
    let port = url.split('/').next().unwrap();
    assert_eq!(
        printed.last().unwrap().trim(),
        format!("ssh -N -L {port}:127.0.0.1:{port} ana@192.0.2.10")
    );
}

/// Told to listen on every address, it gives a link with one, answers there and to no other name, and still wants the
/// token.
#[test]
fn a_server_on_the_network_answers_to_its_addresses() {
    let start = |ip: &str| {
        let database = Arc::new(Database::open_in_memory().unwrap());
        Server::on(
            database,
            None,
            Some(&std::env::temp_dir()),
            ip.parse().unwrap(),
            0,
            false,
            None,
        )
    };
    let server = start("0.0.0.0").unwrap();
    let (host, token) = server
        .url()
        .strip_prefix("http://")
        .unwrap()
        .split_once("/?token=")
        .unwrap();
    let address: SocketAddr = host.parse().unwrap();
    assert!(!address.ip().is_unspecified());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    // over the loopback address, as a firewall may keep this machine from its others
    let to: SocketAddr = (LOCAL, address.port()).into();
    let ask = |host: &str, token| runtime.block_on(get(to, "/api/info", host, token)).0;
    assert_eq!(ask(host, Some(token)), 200);
    assert_eq!(ask(host, None), 401);
    assert_eq!(ask(&format!("evil.example:{}", address.port()), Some(token)), 403);
    // from a page of another site, though it has the token; and from its own
    assert_eq!(ask(&format!("{host}\r\nOrigin: http://evil.example"), Some(token)), 403);
    assert_eq!(ask(&format!("{host}\r\nOrigin: http://{host}"), Some(token)), 200);
    server.stop();
    assert!(server.wait(std::time::Duration::from_secs(20)));
    // an address of documentation, so no computer's
    let refused = start("192.0.2.1");
    assert!(refused.is_err_and(|e| e.to_string().contains("isn't an address of this computer")));
}
