//! A database whose connections may not bring credentials for remote files ([`DatabaseInstance::refuse_client_credentials`]),
//! as a server's: what its operator configures is all there is. C++ has nothing like it; a database an application embeds
//! is not one.
//!
//! What is refused, with an error that says so: `CREATE SECRET` and `DROP SECRET`, setting one of [`SETTINGS`], a proxy
//! with a user name in its address, and credentials in a URL (the file systems ask
//! [`takes_credentials`](pintaildb_common::file_system::FileOpener::takes_credentials)). What is already there is not
//! used, nor shown: persistent secrets, the AWS extension's default secret, and the keys in the environment of the
//! process. So remote files are read anonymously.

use crate::{ClientContext, DatabaseInstance, settings};
use pintaildb_common::Result;
use pintaildb_common::file_system::credentials_refused as refused;
use pintaildb_common::value::Value;

/// The settings that are credentials, or say where this machine has some.
const SETTINGS: &[&str] = &[
    "s3_access_key_id",
    "s3_secret_access_key",
    "s3_session_token",
    "extra_http_headers",
    "http_proxy_username",
    "http_proxy_password",
    "azure_storage_connection_string",
    "azure_credential_chain",
    "azure_proxy_user_name",
    "azure_proxy_password",
];

/// Whether the setting `name` holds credentials.
pub(crate) fn is_credential(name: &str) -> bool {
    SETTINGS.iter().any(|setting| setting.eq_ignore_ascii_case(name))
}

/// The settings with the address of a proxy, which can have a user name and a password in it.
pub(crate) fn is_proxy(name: &str) -> bool {
    ["http_proxy", "azure_http_proxy"]
        .iter()
        .any(|setting| setting.eq_ignore_ascii_case(name))
}

impl DatabaseInstance {
    /// From now on, no connection of this database can give credentials for remote files, nor use or see those of this
    /// machine. It cannot be undone, and is for a database no connection has run a statement on yet.
    pub fn refuse_client_credentials(&self) {
        self.secrets.refuse();
        // `http_proxy` starts as `HTTP_PROXY`, which every connection can read
        if let Ok(proxy) = std::env::var("HTTP_PROXY")
            && let Some((user, host)) = proxy.rsplit_once('@')
        {
            let scheme = user.find("://").map_or("", |at| &user[..at + 3]);
            let address = Value::varchar(format!("{scheme}{host}"));
            settings::set_database_default("http_proxy", address, &mut self.settings.write());
        }
    }

    /// Whether [`DatabaseInstance::refuse_client_credentials`] was called.
    pub(crate) fn refuses_client_credentials(&self) -> bool {
        self.secrets.refused()
    }
}

impl ClientContext {
    /// Refuses `statement` (`CREATE SECRET`, `DROP SECRET`) where the database takes no credentials from its clients.
    pub(crate) fn check_secret_statement(&self, statement: &str) -> Result<()> {
        if self.home.refuses_client_credentials() {
            return Err(refused(statement));
        }
        Ok(())
    }

    /// Refuses to set `name` where it is a credential and the database takes none from its clients. The error does not
    /// say the value.
    pub(crate) fn check_credential_setting(&self, name: &str) -> Result<()> {
        if is_credential(name) && self.home.refuses_client_credentials() {
            return Err(refused(&format!("Setting {}", name.to_lowercase())));
        }
        Ok(())
    }

    /// Refuses the address of a proxy with a user name in it, as [`Self::check_credential_setting`] does.
    pub(crate) fn check_proxy_setting(&self, name: &str, value: &Value) -> Result<()> {
        if is_proxy(name)
            && self.home.refuses_client_credentials()
            && value.try_to_string().is_ok_and(|address| address.contains('@'))
        {
            return Err(refused(&format!("A user name in {}", name.to_lowercase())));
        }
        Ok(())
    }
}

/// What the file systems read of the setting `name`, whose value is `value`, where the database takes no credentials
/// from its clients.
pub(crate) fn setting_without_credentials(name: &str, value: Option<Value>) -> Option<Value> {
    match name {
        // empty and not missing, as the S3 file system then looks in the environment
        "s3_access_key_id" | "s3_secret_access_key" | "s3_session_token" => Some(Value::varchar("")),
        _ if is_credential(name) => None,
        // NULL is what it starts as instead of `HTTP_PROXY`, which is used where the setting is missing
        "azure_http_proxy" => value.filter(|value| !value.is_null()),
        _ => value,
    }
}
