//! The HTTP listener of operations (`[http] listen`): `GET /healthz` (the process answers), `GET /readyz` (it takes
//! clients) and `GET /metrics` (Prometheus). Three fixed GETs with no body need no HTTP library: a request is read up
//! to its blank line, answered, and the connection closed.

use crate::Server;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// The longest request head read; probes and scrapers send far less.
const MAX_REQUEST: usize = 8 * 1024;
/// How long a client may take to send its request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// How long `/metrics` waits for the databases to report their memory before it answers without it.
const MEMORY_TIMEOUT: Duration = Duration::from_secs(5);

/// Serves the operations endpoints on `listener`, until the task is dropped.
pub async fn serve(server: Arc<Server>, listener: TcpListener) -> std::io::Result<()> {
    loop {
        let (socket, _) = listener.accept().await?;
        let server = server.clone();
        tokio::spawn(async move {
            // a prober that goes away is no error of the server
            let _ = answer(server, socket).await;
        });
    }
}

async fn answer(server: Arc<Server>, mut socket: TcpStream) -> std::io::Result<()> {
    let head = match tokio::time::timeout(REQUEST_TIMEOUT, read_head(&mut socket)).await {
        Ok(Ok(Some(head))) => head,
        Ok(Err(error)) => return Err(error),
        // too slow, too long, or closed before its end
        _ => return respond(&mut socket, false, 400, "Bad Request", "text/plain", "bad request\n").await,
    };
    let mut words = head.lines().next().unwrap_or_default().split(' ');
    let (method, target) = (words.next().unwrap_or_default(), words.next().unwrap_or_default());
    let path = target.split('?').next().unwrap_or_default();
    let head_only = method == "HEAD";
    if method != "GET" && !head_only {
        return respond(
            &mut socket,
            false,
            405,
            "Method Not Allowed",
            "text/plain",
            "only GET\n",
        )
        .await;
    }
    match path {
        "/healthz" => respond(&mut socket, head_only, 200, "OK", "text/plain", "ok\n").await,
        "/readyz" => match server.readiness() {
            Ok(()) => respond(&mut socket, head_only, 200, "OK", "text/plain", "ready\n").await,
            Err(why) => {
                let body = format!("not ready: {why}\n");
                respond(&mut socket, head_only, 503, "Service Unavailable", "text/plain", &body).await
            }
        },
        "/metrics" => {
            // the databases' memory takes a query each: on a blocking thread, and left out if it is slow
            let reading = server.clone();
            let memory = tokio::time::timeout(
                MEMORY_TIMEOUT,
                tokio::task::spawn_blocking(move || reading.database_memory()),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
            let body = server.render_metrics_with(memory);
            respond(
                &mut socket,
                head_only,
                200,
                "OK",
                "text/plain; version=0.0.4; charset=utf-8",
                &body,
            )
            .await
        }
        _ => respond(&mut socket, head_only, 404, "Not Found", "text/plain", "not found\n").await,
    }
}

/// The request up to its blank line, or `None` if it is longer than [`MAX_REQUEST`] or ends first.
async fn read_head(socket: &mut TcpStream) -> std::io::Result<Option<String>> {
    let mut buffer = Vec::with_capacity(512);
    let mut chunk = [0u8; 1024];
    loop {
        let read = socket.read(&mut chunk).await?;
        if read == 0 {
            return Ok(None);
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            return Ok(Some(String::from_utf8_lossy(&buffer[..end]).into_owned()));
        }
        if buffer.len() > MAX_REQUEST {
            return Ok(None);
        }
    }
}

async fn respond(
    socket: &mut TcpStream,
    head_only: bool,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &str,
) -> std::io::Result<()> {
    let mut response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    if !head_only {
        response.push_str(body);
    }
    socket.write_all(response.as_bytes()).await?;
    socket.shutdown().await
}
