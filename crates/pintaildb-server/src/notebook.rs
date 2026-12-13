//! The notebook in the browser (`[notebook]`), for the server's users: `pintaildb_notebook::shared` serves it, and
//! asks the server, through [`Users`], who may log in and to which databases. A login checks the password against the
//! user's SCRAM salted password, as Flight SQL's Basic login does, counts towards the lockout of its address, and goes
//! to the audit log as protocol `notebook`. A user's kernel is one connection on the database the server shares with
//! its Postgres and Flight SQL sessions, so the database's limits (memory, threads, statement time) apply to it.

use crate::audit::Login;
use crate::config;
use crate::{Server, lock};
use pintaildb::Database;
use pintaildb_notebook::shared::{Directory, Hub, Settings};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

/// The server's users, as the notebook asks of them.
struct Users {
    server: Arc<Server>,
}

const WRONG: &str = "Wrong user name or password.";

impl Directory for Users {
    fn log_in(&self, user: &str, password: &str, from: IpAddr) -> Result<(), String> {
        if self.server.locked_out(from) {
            return Err("Too many failed logins from your address: try again later.".into());
        }
        let checked = self
            .server
            .user(user)
            .filter(config::User::has_password)
            .and_then(|found| {
                let salt = config::from_hex(&found.salt)?;
                let stored = config::from_hex(&found.salted_password)?;
                let salted =
                    pgwire::api::auth::sasl::scram::gen_salted_password(password, &salt, config::SCRAM_ITERATIONS);
                same(&salted, &stored).then_some(())
            });
        if checked.is_none() {
            self.server.login_failed(from);
            return Err(WRONG.into());
        }
        Ok(())
    }

    fn is_user(&self, user: &str) -> bool {
        self.server.user(user).is_some()
    }

    fn databases(&self, user: &str) -> Vec<String> {
        let Some(user) = self.server.user(user) else {
            return Vec::new();
        };
        let config = self.server.config();
        let mut names: Vec<String> = Vec::new();
        for allowed in &user.databases {
            if allowed == "*" {
                // every database the server knows of: its `[[databases]]`, and the files in its data_dir
                names.extend(config.databases.iter().map(|d| d.name.clone()));
                if let Some(dir) = &config.data_dir
                    && let Ok(entries) = std::fs::read_dir(dir)
                {
                    names.extend(entries.filter_map(|e| {
                        let name = e.ok()?.file_name().into_string().ok()?;
                        name.strip_suffix(".db").map(String::from)
                    }));
                }
                // and the ones open now
                names.extend(lock(&self.server.databases).keys().cloned());
            } else {
                names.push(allowed.clone());
            }
        }
        names.sort();
        names.dedup();
        names
    }

    fn open(&self, user: &str, database: &str) -> Result<Arc<Database>, String> {
        let may = self.server.user(user).is_some_and(|u| u.may_open(database));
        if !may {
            return Err(format!("{user} may not open {database}"));
        }
        self.server.database(database).map_err(|e| e.to_string())
    }

    fn logged(&self, user: &str, from: Option<IpAddr>, how: &str, refused: Option<&str>) {
        let address = from.map(|a| a.to_string()).unwrap_or_default();
        let outcome = if refused.is_some() { Login::Failed } else { Login::Ok };
        let reason = match (how, refused) {
            ("proxy", None) => Some("named by the trusted proxy"),
            (_, reason) => reason,
        };
        self.server
            .audit_login("notebook", &address, Some(user), None, None, outcome, reason);
    }
}

/// Whether `a` and `b` are the same, in a time that doesn't depend on where they differ.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Serves the notebook of `[notebook]` on `listener`, over the server's TLS when it has some, until the task is
/// dropped.
pub async fn serve(server: Arc<Server>, listener: TcpListener) -> std::io::Result<()> {
    let config = server
        .config()
        .notebook
        .clone()
        .ok_or_else(|| std::io::Error::other("no [notebook]"))?;
    let state = config
        .state_dir(server.config().data_dir.as_deref())
        .ok_or_else(|| std::io::Error::other("[notebook] has no state_dir"))?;
    let tls = server.tls.as_ref().map(|(acceptor, _)| acceptor.clone());
    let hub = Hub::new(
        Arc::new(Users { server: server.clone() }),
        Settings {
            folder: config.dir.clone(),
            data: state,
            idle: Duration::from_secs(config.idle_minutes * 60),
            session: Duration::from_secs(config.session_hours * 3600),
            trusted_header: config.trusted_header.clone(),
            trusted_proxies: config.trusted_proxies.clone(),
            secure_cookies: tls.is_some(),
        },
    )?;
    pintaildb_notebook::shared::serve(hub, listener, tls, std::future::pending()).await
}
