//! What protects the connections of a cluster: the secret every call carries, and TLS.

use crate::io_error;
use pintaildb_common::{Error, ErrorKind, Result};
use std::net::SocketAddr;
use std::path::PathBuf;
use tonic::transport::{Certificate, ClientTlsConfig, Identity, ServerTlsConfig};

/// The shortest secret a cluster takes.
pub const MIN_SECRET_BYTES: usize = 16;

/// The TLS of a cluster, the same for its coordinator and its workers: each shows its certificate to the other, as a
/// server and as a client, and takes only one that the cluster's own CA signed. PEM files.
#[derive(Debug, Clone)]
pub struct TlsFiles {
    /// the certificate of the CA that signs the certificates of the cluster's processes, and of nothing else: whoever
    /// has one it signed is let in, given the secret
    pub ca: PathBuf,
    /// this process's certificate, with the chain to the CA, and its private key
    pub cert: PathBuf,
    pub key: PathBuf,
    /// the name that the certificates of the cluster are for; without one, each is for the address its process is
    /// called at
    pub name: Option<String>,
}

/// The secret of a cluster, and its TLS, if it has any.
#[derive(Clone)]
pub struct SecurityOptions {
    pub secret: String,
    pub tls: Option<TlsFiles>,
}

/// [`SecurityOptions`], checked and read.
#[derive(Clone)]
pub(crate) struct Security {
    secret: String,
    tls: Option<Tls>,
}

#[derive(Clone)]
struct Tls {
    ca: Certificate,
    identity: Identity,
    name: Option<String>,
}

impl std::fmt::Debug for SecurityOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // not the secret
        f.debug_struct("SecurityOptions")
            .field("tls", &self.tls)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for Security {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // neither the secret nor the key
        f.debug_struct("Security")
            .field("tls", &self.tls.is_some())
            .finish_non_exhaustive()
    }
}

impl Security {
    pub fn read(options: &SecurityOptions) -> Result<Self> {
        let secret = &options.secret;
        if secret.len() < MIN_SECRET_BYTES || !secret.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(invalid(format!(
                "the cluster secret must be at least {MIN_SECRET_BYTES} printable ASCII characters, without spaces"
            )));
        }
        let tls = options.tls.as_ref().map(|files| {
            let read =
                |path: &PathBuf| std::fs::read(path).map_err(|error| io_error(format!("{}: {error}", path.display())));
            Ok(Tls {
                ca: Certificate::from_pem(read(&files.ca)?),
                identity: Identity::from_pem(read(&files.cert)?, read(&files.key)?),
                name: files.name.clone(),
            })
        });
        Ok(Self {
            secret: secret.clone(),
            tls: tls.transpose()?,
        })
    }

    pub fn secret(&self) -> &str {
        &self.secret
    }

    /// Checks that this process may listen on `address` or call it: without TLS, only on this machine.
    pub fn check_address(&self, address: SocketAddr) -> Result<()> {
        if self.tls.is_none() && !address.ip().is_loopback() {
            return Err(invalid(format!(
                "{address} is not a loopback address, which a cluster without TLS is limited to"
            )));
        }
        Ok(())
    }

    /// The scheme of the addresses of the cluster.
    pub fn scheme(&self) -> &'static str {
        if self.tls.is_some() { "https" } else { "http" }
    }

    /// What this process's service shows its clients, and asks of them.
    pub fn server(&self) -> Option<ServerTlsConfig> {
        self.tls.as_ref().map(|tls| {
            ServerTlsConfig::new()
                .identity(tls.identity.clone())
                .client_ca_root(tls.ca.clone())
                // a client that never ends its handshake
                .timeout(std::time::Duration::from_secs(10))
        })
    }

    /// What this process shows the one it calls, and asks of it.
    pub fn client(&self) -> Option<ClientTlsConfig> {
        self.tls.as_ref().map(|tls| {
            let config = ClientTlsConfig::new()
                .ca_certificate(tls.ca.clone())
                .identity(tls.identity.clone());
            match &tls.name {
                Some(name) => config.domain_name(name.clone()),
                None => config,
            }
        })
    }
}

fn invalid(message: String) -> Error {
    Error::new(ErrorKind::InvalidConfiguration, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cluster_without_tls_stays_on_its_machine() {
        let options = |secret: &str| SecurityOptions {
            secret: secret.to_string(),
            tls: None,
        };
        assert!(Security::read(&options("short")).is_err());
        assert!(Security::read(&options("a secret with spaces in it")).is_err());
        let security = Security::read(&options("0123456789abcdef")).unwrap();
        assert!(security.check_address("127.0.0.1:1".parse().unwrap()).is_ok());
        assert!(security.check_address("[::1]:1".parse().unwrap()).is_ok());
        assert!(security.check_address("0.0.0.0:1".parse().unwrap()).is_err());
        assert!(security.check_address("10.0.0.1:1".parse().unwrap()).is_err());
        assert!(!format!("{security:?} {:?}", options("0123456789abcdef")).contains("0123456789abcdef"));
    }
}
