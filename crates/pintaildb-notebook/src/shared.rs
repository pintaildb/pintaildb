//! The notebook as a service many people log in to, as `pintaildb-server` runs it with a `[notebook]` section: a
//! login form (or a name a trusted proxy vouches for), a session cookie, and for each user and database an app of its
//! own ([`App`], one kernel: one connection on the database the host opens), made at the first request and dropped
//! when idle. The notebooks are one folder everyone shares; each user has an Untitled notebook of their own.
//!
//! Who may log in, and to which databases, is the host's business: it implements [`Directory`]. This crate knows
//! nothing of the server.

use crate::{App, SHARED_CONTENT_SECURITY_POLICY, asset, error, new_token, secure_with, user_routes};
use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, FromRequest, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use pintaildb::Database;
use serde::Deserialize;
use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tower::ServiceExt;

/// What the host knows of its users.
pub trait Directory: Send + Sync + 'static {
    /// Whether `password` is `user`'s, from address `from`; why not, in words the login form shows. It may refuse
    /// an address that failed too often.
    fn log_in(&self, user: &str, password: &str, from: IpAddr) -> Result<(), String>;
    /// Whether `user` is one of the host's users (for a name a trusted proxy sends).
    fn is_user(&self, user: &str) -> bool;
    /// The databases `user` may open, by name.
    fn databases(&self, user: &str) -> Vec<String>;
    /// Database `database` for `user`, shared with the host's other clients; why not.
    fn open(&self, user: &str, database: &str) -> Result<Arc<Database>, String>;
    /// A login that succeeded (`how`: `password` or `proxy`) or failed, for the host's log.
    fn logged(&self, _user: &str, _from: Option<IpAddr>, _how: &str, _refused: Option<&str>) {}
}

/// How a shared server runs.
#[derive(Clone, Debug)]
pub struct Settings {
    /// the notebooks, which every user reads and saves
    pub folder: PathBuf,
    /// each user's own files (their Untitled notebook), under `users/`
    pub data: PathBuf,
    /// how long a user's kernel is kept without a request
    pub idle: Duration,
    /// how long a login lasts
    pub session: Duration,
    /// a header naming the user, which the proxy in front of the server sets once it has logged them in
    pub trusted_header: Option<String>,
    /// the addresses that header is taken from; from any other it is ignored
    pub trusted_proxies: Vec<IpAddr>,
    /// whether the cookie is sent over HTTPS only (the server has TLS)
    pub secure_cookies: bool,
}

/// Whose app it is, as `/api/info` says.
pub(crate) struct Owner {
    pub user: String,
    pub databases: Vec<String>,
}

const COOKIE: &str = "pintaildb_notebook";

struct Session {
    user: String,
    database: Option<String>,
    started: Instant,
}

struct Running {
    router: Router,
    used: Instant,
}

/// The users' sessions and apps.
pub struct Hub {
    directory: Arc<dyn Directory>,
    settings: Settings,
    sessions: Mutex<HashMap<String, Session>>,
    apps: Mutex<HashMap<(String, String), Running>>,
    /// one app is made at a time, so two first requests of a user make one
    making: tokio::sync::Mutex<()>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

impl Hub {
    pub fn new(directory: Arc<dyn Directory>, settings: Settings) -> std::io::Result<Arc<Hub>> {
        std::fs::create_dir_all(&settings.folder)?;
        std::fs::create_dir_all(settings.data.join("users"))?;
        Ok(Arc::new(Hub {
            directory,
            settings,
            sessions: Mutex::new(HashMap::new()),
            apps: Mutex::new(HashMap::new()),
            making: tokio::sync::Mutex::new(()),
        }))
    }

    /// How many users have a kernel now.
    pub fn kernels(&self) -> usize {
        lock(&self.apps).len()
    }

    /// Drops the apps idle too long, and the sessions past their time.
    pub fn sweep(&self) {
        let now = Instant::now();
        lock(&self.apps).retain(|_, running| now.duration_since(running.used) < self.settings.idle);
        lock(&self.sessions).retain(|_, session| now.duration_since(session.started) < self.settings.session);
    }

    fn cookie(&self, token: &str) -> HeaderValue {
        let secure = if self.settings.secure_cookies { "; Secure" } else { "" };
        HeaderValue::from_str(&format!(
            "{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}{secure}",
            self.settings.session.as_secs()
        ))
        .expect("a token is ASCII")
    }

    fn session_token(request: &Request) -> Option<String> {
        request
            .headers()
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .filter_map(|pair| pair.trim().split_once('='))
            .find(|(name, _)| *name == COOKIE)
            .map(|(_, value)| value.to_string())
    }

    /// The session of the request, and whether it was made now (for a name the proxy sent), so its cookie must go
    /// with the answer.
    fn identify(&self, request: &Request, peer: Option<IpAddr>) -> Option<(String, String, bool)> {
        let now = Instant::now();
        let token = Self::session_token(request);
        let known = token.as_ref().and_then(|token| {
            let sessions = lock(&self.sessions);
            let session = sessions.get(token)?;
            (now.duration_since(session.started) < self.settings.session).then(|| session.user.clone())
        });
        let proxied = match (&self.settings.trusted_header, peer) {
            (Some(name), Some(peer)) if self.settings.trusted_proxies.contains(&peer) => request
                .headers()
                .get(name.as_str())
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(String::from),
            _ => None,
        };
        match (proxied, known, token) {
            // the proxy's name wins over a cookie of someone else's
            (Some(user), Some(known), Some(token)) if known == user => Some((token, user, false)),
            (Some(user), _, _) => {
                if !self.directory.is_user(&user) {
                    self.directory
                        .logged(&user, peer, "proxy", Some("not one of the server's users"));
                    return None;
                }
                self.directory.logged(&user, peer, "proxy", None);
                let token = new_token()?;
                lock(&self.sessions).insert(
                    token.clone(),
                    Session {
                        user: user.clone(),
                        database: None,
                        started: now,
                    },
                );
                Some((token, user, true))
            }
            (None, Some(user), Some(token)) => Some((token, user, false)),
            _ => None,
        }
    }

    async fn log_in(self: &Arc<Self>, request: Request, peer: Option<IpAddr>) -> Response {
        #[derive(Deserialize)]
        struct Form {
            user: String,
            password: String,
        }
        let Ok(axum::Form(form)) = axum::Form::<Form>::from_request(request, &()).await else {
            return page(
                StatusCode::BAD_REQUEST,
                &login_form(Some("Give a user name and a password.")),
            );
        };
        let from = peer.unwrap_or(IpAddr::from([127, 0, 0, 1]));
        let directory = self.directory.clone();
        let user = form.user.trim().to_string();
        let checked = {
            let user = user.clone();
            tokio::task::spawn_blocking(move || directory.log_in(&user, &form.password, from)).await
        };
        match checked {
            Ok(Ok(())) => {
                self.directory.logged(&user, peer, "password", None);
                let Some(token) = new_token() else {
                    return page(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        &login_form(Some("No randomness to log in with.")),
                    );
                };
                lock(&self.sessions).insert(
                    token.clone(),
                    Session {
                        user,
                        database: None,
                        started: Instant::now(),
                    },
                );
                let mut response = see_other("/");
                response.headers_mut().insert(header::SET_COOKIE, self.cookie(&token));
                response
            }
            Ok(Err(why)) => {
                self.directory.logged(&user, peer, "password", Some(&why));
                page(StatusCode::UNAUTHORIZED, &login_form(Some(&why)))
            }
            Err(_) => page(
                StatusCode::INTERNAL_SERVER_ERROR,
                &login_form(Some("The login stopped.")),
            ),
        }
    }

    fn log_out(&self, request: &Request) -> Response {
        if let Some(token) = Self::session_token(request) {
            lock(&self.sessions).remove(&token);
        }
        let mut response = see_other("/login");
        response.headers_mut().insert(
            header::SET_COOKIE,
            HeaderValue::from_static("pintaildb_notebook=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"),
        );
        response
    }

    /// The app of `user` on `database`, made if it isn't there.
    async fn app(self: &Arc<Self>, user: &str, database: &str) -> Result<Router, String> {
        let key = (user.to_string(), database.to_string());
        if let Some(running) = lock(&self.apps).get_mut(&key) {
            running.used = Instant::now();
            return Ok(running.router.clone());
        }
        let _making = self.making.lock().await;
        if let Some(running) = lock(&self.apps).get_mut(&key) {
            running.used = Instant::now();
            return Ok(running.router.clone());
        }
        let hub = self.clone();
        let (user, database) = key.clone();
        let made = tokio::task::spawn_blocking(move || -> Result<App, String> {
            let opened = hub.directory.open(&user, &database)?;
            let own = hub.settings.data.join("users").join(hex(&user));
            let mut app = App::new(opened, database.clone(), String::new()).map_err(|e| e.to_string())?;
            app.shared = Some(Owner {
                databases: hub.directory.databases(&user),
                user,
            });
            app.with_notebooks(&hub.settings.folder, None)
                .map(|app| app.with_state(Some(own)))
                .map_err(|e| e.to_string())
        })
        .await
        .map_err(|_| "opening the database stopped".to_string())??;
        let router = user_routes(Arc::new(made));
        lock(&self.apps).insert(
            key,
            Running {
                router: router.clone(),
                used: Instant::now(),
            },
        );
        Ok(router)
    }

    async fn answer(self: Arc<Self>, request: Request) -> Response {
        let peer = request.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip());
        let path = request.uri().path().to_string();
        match (request.method(), path.as_str()) {
            (&Method::GET, "/login") => return page(StatusCode::OK, &login_form(None)),
            (&Method::POST, "/login") => return self.log_in(request, peer).await,
            (&Method::POST, "/logout") => return self.log_out(&request),
            _ => {}
        }
        let Some((token, user, new)) = self.identify(&request, peer) else {
            // the page's own files hold nothing of anyone's
            if path.starts_with("/assets/") || (path.contains('.') && !path[1..].contains('/')) {
                return asset(request.uri().clone()).await;
            }
            if path.starts_with("/api/") {
                return (
                    StatusCode::UNAUTHORIZED,
                    axum::Json(serde_json::json!({ "error": "log in first", "login": "/login" })),
                )
                    .into_response();
            }
            return see_other("/login");
        };
        let mut response = self.answer_user(request, &token, &user, &path).await;
        if new {
            response.headers_mut().insert(header::SET_COOKIE, self.cookie(&token));
        }
        response
    }

    async fn answer_user(self: &Arc<Self>, request: Request, token: &str, user: &str, path: &str) -> Response {
        let databases = self.directory.databases(user);
        if request.method() == Method::POST && path == "/use" {
            #[derive(Deserialize)]
            struct Use {
                database: String,
            }
            let Ok(axum::Form(picked)) = axum::Form::<Use>::from_request(request, &()).await else {
                return see_other("/choose");
            };
            if !databases.contains(&picked.database) {
                return page(
                    StatusCode::FORBIDDEN,
                    &choose_form(user, &databases, None, Some("You can't open that one.")),
                );
            }
            if let Some(session) = lock(&self.sessions).get_mut(token) {
                session.database = Some(picked.database);
            }
            return see_other("/");
        }
        let current = lock(&self.sessions).get(token).and_then(|s| s.database.clone());
        if request.method() == Method::GET && path == "/choose" {
            return page(StatusCode::OK, &choose_form(user, &databases, current.as_deref(), None));
        }
        let database = match current {
            Some(database) if databases.contains(&database) => database,
            _ if databases.len() == 1 => {
                let only = databases[0].clone();
                if let Some(session) = lock(&self.sessions).get_mut(token) {
                    session.database = Some(only.clone());
                }
                only
            }
            _ if path.starts_with("/api/") => {
                return (
                    StatusCode::CONFLICT,
                    axum::Json(serde_json::json!({ "error": "pick a database first", "login": "/choose" })),
                )
                    .into_response();
            }
            _ if databases.is_empty() => {
                return page(
                    StatusCode::FORBIDDEN,
                    &choose_form(
                        user,
                        &databases,
                        None,
                        Some("You may open no database here: ask the server's operator."),
                    ),
                );
            }
            _ => return see_other("/choose"),
        };
        match self.app(user, &database).await {
            Ok(router) => router.oneshot(request).await.unwrap_or_else(|never| match never {}),
            Err(why) if path.starts_with("/api/") => error(StatusCode::SERVICE_UNAVAILABLE, &why),
            Err(why) => page(
                StatusCode::SERVICE_UNAVAILABLE,
                &choose_form(user, &databases, None, Some(&format!("{database} didn't open: {why}"))),
            ),
        }
    }
}

/// The routes of the hub: everything goes through [`Hub::answer`].
pub fn router(hub: Arc<Hub>) -> Router {
    Router::new()
        .fallback(|State(hub): State<Arc<Hub>>, request: Request| async move {
            let mut response = hub.answer(request).await;
            secure_with(&mut response, SHARED_CONTENT_SECURITY_POLICY);
            response
        })
        .with_state(hub)
}

/// Serves `hub` on `listener`, over TLS with `tls`, until `shutdown` completes; sweeps idle kernels each minute.
pub async fn serve(
    hub: Arc<Hub>,
    listener: TcpListener,
    tls: Option<tokio_rustls::TlsAcceptor>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let sweeper = {
        let hub = Arc::downgrade(&hub);
        tokio::spawn(async move {
            let mut every = tokio::time::interval(Duration::from_secs(60));
            loop {
                every.tick().await;
                match hub.upgrade() {
                    Some(hub) => hub.sweep(),
                    None => return,
                }
            }
        })
    };
    let app = router(hub);
    let served = match tls {
        None => {
            axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
                .with_graceful_shutdown(shutdown)
                .await
        }
        Some(acceptor) => {
            tokio::pin!(shutdown);
            loop {
                let (socket, peer) = tokio::select! {
                    accepted = listener.accept() => accepted?,
                    _ = &mut shutdown => break Ok(()),
                };
                let acceptor = acceptor.clone();
                let app = app.clone();
                tokio::spawn(async move {
                    let Ok(stream) = acceptor.accept(socket).await else {
                        return;
                    };
                    let service =
                        hyper::service::service_fn(move |mut request: hyper::Request<hyper::body::Incoming>| {
                            request.extensions_mut().insert(ConnectInfo(peer));
                            app.clone().oneshot(request.map(Body::new))
                        });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                        .await;
                });
            }
        }
    };
    sweeper.abort();
    served
}

fn hex(text: &str) -> String {
    text.bytes().map(|b| format!("{b:02x}")).collect()
}

fn see_other(to: &'static str) -> Response {
    (StatusCode::SEE_OTHER, [(header::LOCATION, to)]).into_response()
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn page(status: StatusCode, body: &str) -> Response {
    let html = format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" \
         content=\"width=device-width, initial-scale=1\"><title>PintailDB notebook</title><style>{STYLE}</style>\
         </head><body><main>{body}</main></body></html>"
    );
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        html,
    )
        .into_response()
}

const STYLE: &str = "body{font:15px/1.5 Inter,system-ui,sans-serif;color:#1c2024;background:#f7f8fa;margin:0;\
display:grid;place-items:center;min-height:100vh}main{background:#fff;border:1px solid #e3e6ea;border-radius:12px;\
padding:28px 32px;width:min(360px,calc(100vw - 48px))}h1{font-size:19px;margin:0 0 4px}p{margin:0 0 16px;\
color:#5f6670;font-size:14px}label{display:block;font-weight:500;font-size:14px;margin:12px 0 4px}\
input{width:100%;box-sizing:border-box;font:inherit;padding:8px 10px;border:1px solid #c9ced4;border-radius:8px}\
input:focus-visible,button:focus-visible{outline:2px solid #2459c9;outline-offset:1px}button{font:500 15px Inter,\
system-ui,sans-serif;margin-top:18px;width:100%;height:38px;border:0;border-radius:8px;background:#2563eb;\
color:#fff;cursor:pointer}.problem{color:#b42318;font-weight:500}.dbs button{text-align:left;padding:0 12px;\
background:#fff;color:#1c2024;border:1px solid #e3e6ea;margin-top:8px}.dbs button.on{border-color:#2563eb}\
.out{background:none;color:#5f6670;border:0;width:auto;height:auto;margin-top:14px;padding:0;text-decoration:underline}";

fn login_form(problem: Option<&str>) -> String {
    let problem = problem
        .map(|p| format!("<p class=\"problem\" role=\"alert\">{}</p>", escape(p)))
        .unwrap_or_default();
    format!(
        "<h1>PintailDB notebook</h1><p>Log in with your PintailDB server user.</p>{problem}\
         <form method=\"post\" action=\"/login\"><label for=\"user\">User</label>\
         <input id=\"user\" name=\"user\" autocomplete=\"username\" required autofocus>\
         <label for=\"password\">Password</label><input id=\"password\" name=\"password\" type=\"password\" \
         autocomplete=\"current-password\" required><button type=\"submit\">Log in</button></form>"
    )
}

fn choose_form(user: &str, databases: &[String], current: Option<&str>, problem: Option<&str>) -> String {
    let problem = problem
        .map(|p| format!("<p class=\"problem\" role=\"alert\">{}</p>", escape(p)))
        .unwrap_or_default();
    let buttons: String = databases
        .iter()
        .map(|d| {
            let on = if Some(d.as_str()) == current {
                " class=\"on\" aria-current=\"true\""
            } else {
                ""
            };
            format!(
                "<button type=\"submit\" name=\"database\" value=\"{0}\"{on}>{0}</button>",
                escape(d)
            )
        })
        .collect();
    format!(
        "<h1>Pick a database</h1><p>Logged in as {}. Your notebooks run on the database you pick; you can change it \
         later.</p>{problem}<form class=\"dbs\" method=\"post\" action=\"/use\">{buttons}</form>\
         <form method=\"post\" action=\"/logout\"><button class=\"out\" type=\"submit\">Log out</button></form>",
        escape(user)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_escape_what_they_show() {
        assert!(login_form(Some("<b>")).contains("&lt;b&gt;"));
        let chosen = choose_form("a\"b", &["sales".into(), "x<y".into()], Some("sales"), None);
        assert!(chosen.contains("Logged in as a&quot;b"));
        assert!(chosen.contains("value=\"x&lt;y\""));
        assert!(chosen.contains("value=\"sales\" class=\"on\""));
        assert_eq!(hex("ä"), "c3a4");
    }
}
