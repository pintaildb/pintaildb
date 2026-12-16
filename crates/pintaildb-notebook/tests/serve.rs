//! The notebook server over real HTTP: the web app's files, the token on `/api`, and the `Host` check.

use pintaildb::Database;
use pintaildb_notebook::server::Server;
use pintaildb_notebook::{App, serve};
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
    let mut stream = TcpStream::connect(address).await.unwrap();
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{auth}Connection: close\r\n\r\n");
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
    let server = Server::on(database.clone(), None, Some(&dir), 0).unwrap();
    assert!(server.url().starts_with("http://127.0.0.1:"));
    assert!(Arc::strong_count(&database) > 1);
    assert!(!server.wait(std::time::Duration::ZERO));
    server.stop();
    assert!(server.wait(std::time::Duration::from_secs(20)));
    assert_eq!(Arc::strong_count(&database), 1);
    let refused = Server::on(database, Some("sales.db".into()), Some(&dir), 0);
    assert!(refused.is_err_and(|e| e.to_string().contains("not a notebook")));
}
