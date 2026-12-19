//! The notebook as a shared service (`shared`): logins, a session cookie or a trusted proxy's header, a kernel for
//! each user and database, a folder everyone shares, and the connections left to the server's operator.

use pintaildb::Database;
use pintaildb_notebook::shared::{Directory, Hub, Settings, serve};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Two users: asha opens `sales`, ben `sales` and `hr`; each password is the name backwards.
struct Users {
    databases: Mutex<HashMap<String, Arc<Database>>>,
}

impl Directory for Users {
    fn log_in(&self, user: &str, password: &str, _from: IpAddr) -> Result<(), String> {
        let ok = matches!(user, "asha" | "ben") && password == user.chars().rev().collect::<String>();
        ok.then_some(()).ok_or_else(|| "Wrong user name or password.".into())
    }
    fn is_user(&self, user: &str) -> bool {
        matches!(user, "asha" | "ben")
    }
    fn databases(&self, user: &str) -> Vec<String> {
        match user {
            "asha" => vec!["sales".into()],
            "ben" => vec!["hr".into(), "sales".into()],
            _ => vec![],
        }
    }
    fn open(&self, _user: &str, database: &str) -> Result<Arc<Database>, String> {
        let mut open = self.databases.lock().unwrap();
        if let Some(found) = open.get(database) {
            return Ok(found.clone());
        }
        let made = Arc::new(Database::open_in_memory().map_err(|e| e.to_string())?);
        open.insert(database.into(), made.clone());
        Ok(made)
    }
}

struct Answer {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Answer {
    fn header(&self, name: &str) -> &str {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map_or("", |(_, v)| v.as_str())
    }
    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&self.body)))
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }
    /// The session the answer's cookie sets.
    fn cookie(&self) -> String {
        let set = self.header("set-cookie");
        assert!(set.contains("HttpOnly") && set.contains("SameSite=Strict"), "{set}");
        set.split(';').next().unwrap().to_string()
    }
}

async fn send(address: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Answer {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: notebooks.example.com\r\nConnection: close\r\n");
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
        body: raw[split + 4..].to_vec(),
    }
}

const FORM: (&str, &str) = ("Content-Type", "application/x-www-form-urlencoded");
const JSON: (&str, &str) = ("Content-Type", "application/json");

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

async fn start(dir: &std::path::Path) -> (SocketAddr, Arc<Hub>) {
    let hub = Hub::new(
        Arc::new(Users {
            databases: Mutex::new(HashMap::new()),
        }),
        Settings {
            folder: dir.join("notebooks"),
            data: dir.join("data"),
            idle: Duration::from_secs(600),
            session: Duration::from_secs(3600),
            trusted_header: Some("x-forwarded-user".into()),
            trusted_proxies: vec![IpAddr::from([127, 0, 0, 1])],
            secure_cookies: false,
        },
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(serve(hub.clone(), listener, None, std::future::pending()));
    (address, hub)
}

fn temp_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("pintail-notebook-shared-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn users_log_in_and_each_get_a_kernel_of_their_own() {
    let dir = temp_dir();
    let (address, hub) = start(&dir).await;

    // nothing without a login, but the page's own files
    let page = send(address, "GET", "/", &[], "").await;
    assert_eq!((page.status, page.header("location")), (303, "/login"));
    let api = send(address, "GET", "/api/info", &[], "").await;
    assert_eq!(api.status, 401);
    assert_eq!(api.json()["login"], "/login");
    assert_eq!(send(address, "GET", "/login", &[], "").await.status, 200);
    // the login form may post, to this server alone
    assert!(
        send(address, "GET", "/login", &[], "")
            .await
            .header("content-security-policy")
            .contains("form-action 'self'")
    );

    let wrong = log_in(address, "asha", "asha").await;
    assert_eq!(wrong.status, 401);
    assert!(wrong.text().contains("Wrong user name or password."));
    assert!(wrong.header("set-cookie").is_empty());

    // asha may open one database: it is hers at once
    let asha = log_in(address, "asha", "ahsa").await;
    assert_eq!((asha.status, asha.header("location")), (303, "/"));
    let asha = asha.cookie();
    let info = send(address, "GET", "/api/info", &[("Cookie", &asha)], "").await.json();
    assert_eq!(info["database"], "sales");
    assert_eq!(
        info["shared"],
        serde_json::json!({ "user": "asha", "databases": ["sales"] })
    );
    assert_eq!(info["keeps_state"], true);
    // one user can't stop the server for the others: it has no such route
    assert_eq!(info["can_stop"], false);
    let stop = send(address, "POST", "/api/stop", &[("Cookie", &asha)], "").await;
    assert_eq!(stop.status, 404);
    assert_eq!(
        send(address, "GET", "/api/info", &[("Cookie", &asha)], "").await.status,
        200
    );

    // ben picks one of his two
    let ben = log_in(address, "ben", "neb").await.cookie();
    let unpicked = send(address, "GET", "/api/info", &[("Cookie", &ben)], "").await;
    assert_eq!(
        (unpicked.status, unpicked.json()["login"].as_str()),
        (409, Some("/choose"))
    );
    assert_eq!(
        send(address, "GET", "/", &[("Cookie", &ben)], "")
            .await
            .header("location"),
        "/choose"
    );
    let refused = send(address, "POST", "/use", &[("Cookie", &ben), FORM], "database=payroll").await;
    assert_eq!(refused.status, 403);
    let picked = send(address, "POST", "/use", &[("Cookie", &ben), FORM], "database=sales").await;
    assert_eq!(picked.header("location"), "/");
    assert_eq!(
        send(address, "GET", "/api/info", &[("Cookie", &ben)], "").await.json()["database"],
        "sales"
    );

    // one database, two kernels: a table is shared, a temporary one is the session's
    let run = |cookie: String, sql: &'static str| async move {
        send(
            address,
            "POST",
            "/api/run",
            &[("Cookie", &cookie), JSON],
            &serde_json::json!({ "sql": sql, "rows": 10 }).to_string(),
        )
        .await
    };
    assert_eq!(
        run(asha.clone(), "CREATE TABLE orders AS SELECT 1 AS id").await.status,
        200
    );
    assert_eq!(
        run(asha.clone(), "CREATE TEMP TABLE mine AS SELECT 1 AS id")
            .await
            .status,
        200
    );
    assert_eq!(run(ben.clone(), "SELECT * FROM orders").await.status, 200);
    let theirs = run(ben.clone(), "SELECT * FROM mine").await;
    assert_ne!(theirs.status, 200, "{}", theirs.text());
    assert_eq!(hub.kernels(), 2);

    // a notebook one saves, the other reads
    let saved = send(
        address,
        "PUT",
        "/api/notebooks/team.pnb",
        &[("Cookie", &asha), JSON],
        &serde_json::json!({ "notebook": { "format": "pintaildb-notebook/2", "cells": [] } }).to_string(),
    )
    .await;
    assert!(saved.status < 300, "{} {}", saved.status, saved.text());
    let listed = send(address, "GET", "/api/notebooks", &[("Cookie", &ben)], "")
        .await
        .json();
    assert!(listed.to_string().contains("team.pnb"), "{listed}");

    // the connections are the operator's
    assert_eq!(
        send(address, "GET", "/api/connections", &[("Cookie", &asha)], "")
            .await
            .status,
        403
    );

    // a name the proxy vouches for logs in without a password, if it is a user
    let proxied = send(address, "GET", "/api/info", &[("X-Forwarded-User", "asha")], "").await;
    assert_eq!(proxied.status, 200);
    assert_eq!(proxied.json()["shared"]["user"], "asha");
    assert!(!proxied.cookie().is_empty());
    assert_eq!(
        send(address, "GET", "/api/info", &[("X-Forwarded-User", "mallory")], "")
            .await
            .status,
        401
    );

    // logged out, the cookie is no good
    let out = send(address, "POST", "/logout", &[("Cookie", &asha)], "").await;
    assert_eq!(out.header("location"), "/login");
    assert_eq!(
        send(address, "GET", "/api/info", &[("Cookie", &asha)], "").await.status,
        401
    );
    let _ = std::fs::remove_dir_all(&dir);
}
