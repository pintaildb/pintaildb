//! Connections: the credentials the notebook reads cloud storage and web files with (S3, R2, Google Cloud Storage,
//! Azure, HTTP), kept as the engine's persistent secrets (`CREATE PERSISTENT SECRET`, a file each under the
//! `secret_directory`, readable by its owner alone), never in a notebook file. A notebook names the connections it
//! uses (`"connections"`), so `--run` can say which one a machine lacks before a cell fails on it.
//!
//! The page builds its forms from [`KINDS`]: what each kind of connection is, how it may get its credentials, and the
//! options of each way. Only those names reach SQL; the values go in as quoted strings, or `true`/`false`.

use pintaildb::arrow::array::RecordBatch;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

use crate::explore::run_to_end;
use crate::kernel::{Failure, Kernel};
use pintaildb::{Error, ErrorKind};

/// An option of a way of getting credentials.
#[derive(Serialize, Clone, Copy, Debug)]
pub struct Opt {
    pub key: &'static str,
    pub label: &'static str,
    /// shown as dots, and redacted when listed
    pub secret: bool,
    /// `true` or `false`
    pub boolean: bool,
    /// it must be given
    pub required: bool,
    /// a word under the field
    pub hint: &'static str,
}

const fn opt(key: &'static str, label: &'static str) -> Opt {
    Opt {
        key,
        label,
        secret: false,
        boolean: false,
        required: false,
        hint: "",
    }
}

const fn needed(o: Opt) -> Opt {
    Opt { required: true, ..o }
}

const fn hidden(o: Opt) -> Opt {
    Opt { secret: true, ..o }
}

const fn yes_no(o: Opt) -> Opt {
    Opt { boolean: true, ..o }
}

const fn hint(o: Opt, hint: &'static str) -> Opt {
    Opt { hint, ..o }
}

/// A way of getting credentials: a secret provider.
#[derive(Serialize, Clone, Copy, Debug)]
pub struct Provider {
    pub name: &'static str,
    pub label: &'static str,
    pub options: &'static [Opt],
}

/// A kind of connection: a secret type.
#[derive(Serialize, Clone, Copy, Debug)]
pub struct Kind {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub label: &'static str,
    /// the URLs it is for, as a scope starts
    pub prefixes: &'static [&'static str],
    pub providers: &'static [Provider],
}

const REGION: Opt = hint(opt("region", "Region"), "us-east-1, eu-west-1, …");
const ENDPOINT: Opt = hint(
    opt("endpoint", "Endpoint"),
    "for S3-compatible storage (MinIO, Ceph): host:port",
);

pub const KINDS: &[Kind] = &[
    Kind {
        kind: "s3",
        label: "Amazon S3",
        prefixes: &["s3://", "s3a://", "s3n://"],
        providers: &[
            Provider {
                name: "config",
                label: "Access key",
                options: &[
                    needed(opt("key_id", "Access key ID")),
                    needed(hidden(opt("secret", "Secret access key"))),
                    REGION,
                    hidden(opt("session_token", "Session token")),
                    ENDPOINT,
                    hint(
                        opt("url_style", "URL style"),
                        "path, for most S3-compatible storage; vhost by default",
                    ),
                    yes_no(opt("use_ssl", "Use HTTPS")),
                ],
            },
            Provider {
                name: "credential_chain",
                label: "AWS credential chain",
                options: &[
                    hint(opt("chain", "Chain"), "env;config;sts;sso;instance, or a part of it"),
                    hint(opt("profile", "Profile"), "a profile of ~/.aws/config"),
                    REGION,
                    ENDPOINT,
                ],
            },
        ],
    },
    Kind {
        kind: "r2",
        label: "Cloudflare R2",
        prefixes: &["r2://"],
        providers: &[Provider {
            name: "config",
            label: "Access key",
            options: &[
                needed(opt("account_id", "Account ID")),
                needed(opt("key_id", "Access key ID")),
                needed(hidden(opt("secret", "Secret access key"))),
            ],
        }],
    },
    Kind {
        kind: "gcs",
        label: "Google Cloud Storage",
        prefixes: &["gcs://", "gs://"],
        providers: &[Provider {
            name: "config",
            label: "HMAC key",
            options: &[
                needed(opt("key_id", "Access key ID")),
                needed(hidden(opt("secret", "Secret"))),
            ],
        }],
    },
    Kind {
        kind: "azure",
        label: "Azure Blob Storage",
        prefixes: &["az://", "azure://", "abfss://"],
        providers: &[
            Provider {
                name: "config",
                label: "Connection string",
                options: &[needed(hidden(opt("connection_string", "Connection string")))],
            },
            Provider {
                name: "credential_chain",
                label: "Azure credential chain",
                options: &[
                    needed(opt("account_name", "Storage account")),
                    hint(opt("chain", "Chain"), "cli;managed_identity;env, or a part of it"),
                ],
            },
            Provider {
                name: "service_principal",
                label: "Service principal",
                options: &[
                    needed(opt("tenant_id", "Tenant ID")),
                    needed(opt("client_id", "Client ID")),
                    needed(hidden(opt("client_secret", "Client secret"))),
                    needed(opt("account_name", "Storage account")),
                ],
            },
        ],
    },
    Kind {
        kind: "http",
        label: "HTTP(S)",
        prefixes: &["https://", "http://"],
        providers: &[Provider {
            name: "config",
            label: "Bearer token",
            options: &[
                needed(hidden(opt("bearer_token", "Bearer token"))),
                hint(opt("http_proxy", "Proxy"), "host:port"),
            ],
        }],
    },
];

/// A connection as the page asks for one.
#[derive(Deserialize, Debug, Default)]
pub struct New {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub provider: Option<String>,
    /// the URLs it is for (`s3://sales/`); every URL of its kind when none
    #[serde(default)]
    pub scope: Vec<String>,
    #[serde(default)]
    pub options: BTreeMap<String, String>,
}

/// Whether `name` can name a connection: a letter or `_`, then letters, digits and `_`, at most 63.
pub fn check_name(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    if !first_ok || name.len() > 63 || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(format!(
            "A connection's name is a letter or _, then letters, digits and _: not {}",
            quoted(name)
        ));
    }
    Ok(())
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// The `CREATE OR REPLACE PERSISTENT SECRET` statement of `new`; why not, when a name, kind, way, option or value
/// isn't one the engine takes.
pub fn create_sql(new: &New) -> Result<String, String> {
    check_name(&new.name)?;
    let kind = KINDS
        .iter()
        .find(|k| k.kind == new.kind)
        .ok_or_else(|| format!("No kind of connection {}", quoted(&new.kind)))?;
    let provider = match new.provider.as_deref() {
        None | Some("") => &kind.providers[0],
        Some(name) => kind
            .providers
            .iter()
            .find(|p| p.name == name)
            .ok_or_else(|| format!("{} has no way {}", kind.label, quoted(name)))?,
    };
    let mut parts = vec![format!("TYPE {}", kind.kind), format!("PROVIDER {}", provider.name)];
    for o in provider.options {
        let given = new.options.get(o.key).map(|v| v.trim()).filter(|v| !v.is_empty());
        match given {
            None if o.required => return Err(format!("{} needs {}", provider.label, o.label)),
            None => {}
            Some(value) if o.boolean => match value.to_ascii_lowercase().as_str() {
                "true" | "false" => parts.push(format!("{} {}", o.key.to_uppercase(), value.to_ascii_lowercase())),
                _ => return Err(format!("{} is true or false", o.label)),
            },
            Some(value) => parts.push(format!("{} {}", o.key.to_uppercase(), quoted(value))),
        }
    }
    if let Some(key) = new
        .options
        .keys()
        .find(|k| !provider.options.iter().any(|o| o.key == k.as_str()))
    {
        return Err(format!("{} has no option {}", provider.label, quoted(key)));
    }
    let scope: Vec<&str> = new.scope.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
    if let Some(wrong) = scope.iter().find(|s| !kind.prefixes.iter().any(|p| s.starts_with(p))) {
        return Err(format!(
            "{} is not a URL of {}: it starts with {}",
            quoted(wrong),
            kind.label,
            kind.prefixes.join(" or ")
        ));
    }
    if !scope.is_empty() {
        let list: Vec<String> = scope.iter().map(|s| quoted(s)).collect();
        parts.push(if list.len() == 1 {
            format!("SCOPE {}", list[0])
        } else {
            format!("SCOPE ({})", list.join(", "))
        });
    }
    Ok(format!(
        "CREATE OR REPLACE PERSISTENT SECRET {} ({})",
        new.name,
        parts.join(", ")
    ))
}

/// Error text with the values given in place of themselves taken out, so a secret never comes back in a message.
fn scrubbed(mut text: String, new: &New) -> String {
    for value in new.options.values().map(|v| v.trim()).filter(|v| v.len() >= 4) {
        text = text.replace(value, "…");
    }
    text
}

/// A connection as it is listed: its secret values redacted by the engine.
#[derive(Serialize, Debug, PartialEq)]
pub struct Listed {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub provider: String,
    pub persistent: bool,
    pub scope: Vec<String>,
    /// its options, as `key=value` pairs, secrets as `redacted`
    pub details: Vec<(String, String)>,
}

fn text_of(batch: &RecordBatch, column: &str, row: usize) -> String {
    let Some(array) = batch.column_by_name(column) else {
        return String::new();
    };
    let options = pintaildb::arrow::util::display::FormatOptions::default();
    pintaildb::arrow::util::display::ArrayFormatter::try_new(array.as_ref(), &options)
        .map(|f| f.value(row).to_string())
        .unwrap_or_default()
}

/// The `key=value` pairs of a redacted secret string, but those the table shows in columns of their own.
fn details_of(secret_string: &str) -> Vec<(String, String)> {
    secret_string
        .split(';')
        .filter_map(|pair| pair.split_once('='))
        .filter(|(key, _)| !matches!(*key, "name" | "type" | "provider" | "serializable" | "scope"))
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

/// The connections the database has: its secrets, persistent ones and those of the session.
pub fn list(kernel: &Kernel) -> Result<Vec<Listed>, Failure> {
    let batches = run_to_end(
        kernel,
        "SELECT name, type, provider, persistent, array_to_string(scope, chr(10)) AS scope, secret_string FROM pintaildb_secrets() ORDER BY name",
    )?;
    let mut found = Vec::new();
    for batch in &batches {
        for row in 0..batch.num_rows() {
            let scope = text_of(batch, "scope", row);
            found.push(Listed {
                name: text_of(batch, "name", row),
                kind: text_of(batch, "type", row),
                provider: text_of(batch, "provider", row),
                persistent: text_of(batch, "persistent", row) == "true",
                scope: scope.split('\n').filter(|s| !s.is_empty()).map(String::from).collect(),
                details: details_of(&text_of(batch, "secret_string", row)),
            });
        }
    }
    Ok(found)
}

/// Where persistent connections are kept: the `secret_directory` set, else the engine's default under the home
/// folder.
pub fn directory(kernel: &Kernel) -> Option<String> {
    let batches = run_to_end(kernel, "SELECT current_setting('secret_directory') AS d").ok()?;
    let set = batches
        .iter()
        .find(|b| b.num_rows() > 0)
        .map(|b| text_of(b, "d", 0))
        .unwrap_or_default();
    if !set.is_empty() {
        return Some(set);
    }
    let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).ok()?;
    Some(format!("{}/.pintaildb/stored_secrets", home.trim_end_matches('/')))
}

/// Makes connection `new` (or replaces the one of its name).
pub fn create(kernel: &Kernel, new: &New) -> Result<(), Failure> {
    let sql = create_sql(new).map_err(|why| Failure::Sql(Error::new(ErrorKind::Invalid, why)))?;
    run_to_end(kernel, &sql).map(|_| ()).map_err(|failure| match failure {
        Failure::Sql(mut e) => {
            e.message = scrubbed(e.message, new);
            Failure::Sql(e)
        }
        other => other,
    })
}

/// Removes connection `name`; whether there was one.
pub fn remove(kernel: &Kernel, name: &str) -> Result<bool, Failure> {
    check_name(name).map_err(|why| Failure::Sql(Error::new(ErrorKind::Invalid, why)))?;
    let Some(found) = list(kernel)?.into_iter().find(|c| c.name.eq_ignore_ascii_case(name)) else {
        return Ok(false);
    };
    let persistent = if found.persistent { "PERSISTENT " } else { "" };
    run_to_end(kernel, &format!("DROP {persistent}SECRET {}", found.name))?;
    Ok(true)
}

/// The kind of connection a URL needs; `None` for a local path.
pub fn kind_of(path: &str) -> Option<&'static Kind> {
    let lower = path.trim().to_ascii_lowercase();
    KINDS.iter().find(|k| k.prefixes.iter().any(|p| lower.starts_with(p)))
}

/// What a check of `path` found: the connection it would use, and the first files there (or why none).
pub fn check(kernel: &Kernel, path: &str) -> Value {
    let path = path.trim();
    let Some(kind) = kind_of(path) else {
        return json!({ "error": "Give a URL: s3://, r2://, gs://, az://, https:// …" });
    };
    let mut out = json!({ "type": kind.kind });
    let which = format!("SELECT name FROM which_secret({}, {})", quoted(path), quoted(kind.kind));
    match run_to_end(kernel, &which) {
        Ok(batches) => {
            if let Some(batch) = batches.iter().find(|b| b.num_rows() > 0) {
                out["connection"] = text_of(batch, "name", 0).into();
            }
        }
        Err(failure) => out["error"] = failure_text(failure).into(),
    }
    // a web server lists no files; reading a URL is the cell's business
    if kind.kind != "http" && out.get("error").is_none() {
        let pattern = if path.ends_with('/') {
            format!("{path}*")
        } else {
            path.to_string()
        };
        let glob = format!("SELECT file FROM glob({}) LIMIT 11", quoted(&pattern));
        match run_to_end(kernel, &glob) {
            Ok(batches) => {
                let mut files: Vec<String> = Vec::new();
                for batch in &batches {
                    for row in 0..batch.num_rows() {
                        files.push(text_of(batch, "file", row));
                    }
                }
                out["more"] = (files.len() > 10).into();
                files.truncate(10);
                out["files"] = files.into();
            }
            Err(failure) => out["error"] = failure_text(failure).into(),
        }
    }
    out
}

fn failure_text(failure: Failure) -> String {
    match failure {
        Failure::Sql(e) => e.message,
        _ => "the kernel stopped".into(),
    }
}

/// The connections `names` (a notebook's) the database lacks.
pub fn missing(kernel: &Kernel, names: &[String]) -> Result<Vec<String>, Failure> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let have = list(kernel)?;
    Ok(names
        .iter()
        .filter(|n| !have.iter().any(|c| c.name.eq_ignore_ascii_case(n)))
        .cloned()
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new(kind: &str, provider: Option<&str>, options: &[(&str, &str)], scope: &[&str]) -> New {
        New {
            name: "lake".into(),
            kind: kind.into(),
            provider: provider.map(String::from),
            scope: scope.iter().map(|s| s.to_string()).collect(),
            options: options.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        }
    }

    #[test]
    fn makes_the_statement_from_the_options_it_knows() {
        assert_eq!(
            create_sql(&new(
                "s3",
                None,
                &[
                    ("key_id", "AKIA"),
                    ("secret", "it's"),
                    ("use_ssl", "False"),
                    ("region", " ")
                ],
                &["s3://sales/"]
            ))
            .unwrap(),
            "CREATE OR REPLACE PERSISTENT SECRET lake (TYPE s3, PROVIDER config, KEY_ID 'AKIA', SECRET 'it''s', \
             USE_SSL false, SCOPE 's3://sales/')"
        );
        assert_eq!(
            create_sql(&new(
                "azure",
                Some("credential_chain"),
                &[("account_name", "acct")],
                &["az://a/", "az://b/"]
            ))
            .unwrap(),
            "CREATE OR REPLACE PERSISTENT SECRET lake (TYPE azure, PROVIDER credential_chain, ACCOUNT_NAME 'acct', \
             SCOPE ('az://a/', 'az://b/'))"
        );
    }

    #[test]
    fn refuses_what_it_doesnt_know() {
        let refused = |n: New| create_sql(&n).unwrap_err();
        assert!(refused(new("ftp", None, &[], &[])).contains("No kind"));
        assert!(refused(new("s3", Some("magic"), &[], &[])).contains("no way"));
        assert!(refused(new("s3", None, &[("key_id", "a")], &[])).contains("needs Secret access key"));
        assert!(
            refused(new(
                "s3",
                None,
                &[("key_id", "a"), ("secret", "b"), ("x) ; DROP", "c")],
                &[]
            ))
            .contains("no option")
        );
        assert!(
            refused(new(
                "s3",
                None,
                &[("key_id", "a"), ("secret", "b"), ("use_ssl", "maybe")],
                &[]
            ))
            .contains("true or false")
        );
        assert!(refused(new("s3", None, &[("key_id", "a"), ("secret", "b")], &["az://x/"])).contains("not a URL"));
        let mut bad = new("http", None, &[("bearer_token", "t")], &[]);
        bad.name = "a b".into();
        assert!(refused(bad).contains("name"));
    }

    #[test]
    fn reads_a_redacted_secret_string() {
        assert_eq!(
            details_of("name=a;type=s3;provider=config;serializable=true;scope=s3://x/;key_id=AK;secret=redacted"),
            vec![("key_id".into(), "AK".into()), ("secret".into(), "redacted".into())]
        );
        assert_eq!(kind_of("GS://bucket/x").map(|k| k.kind), Some("gcs"));
        assert!(kind_of("/data/x.parquet").is_none());
    }
}
