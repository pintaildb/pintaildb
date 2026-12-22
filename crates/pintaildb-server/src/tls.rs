//! TLS for clients: the certificate chain and key of the `[tls]` section, served with rustls.

use crate::config::Tls;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use std::sync::Arc;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::ring;

/// The ALPN protocol of a Postgres client that starts with TLS at once (`sslnegotiation=direct`).
const POSTGRES_ALPN: &[u8] = b"postgresql";

/// The ALPN protocol of the notebook's listener, which speaks HTTP/1.1 only. A browser offers it beside `h2`, and
/// rustls refuses a client that offers protocols of which the listener has none.
const HTTP_ALPN: &[u8] = b"http/1.1";

/// The `[tls]` section, loaded: an acceptor for each protocol served with its certificate. The Flight SQL listener
/// has its own, made by tonic.
pub struct ServerTls {
    pub postgres: TlsAcceptor,
    pub notebook: TlsAcceptor,
    /// the certificate chain as PEM, which SCRAM channel binding hashes
    pub certificates: Vec<u8>,
}

/// Loads the certificate chain and key of `tls`.
pub fn load(tls: &Tls) -> Result<ServerTls, String> {
    let pem = std::fs::read(&tls.cert).map_err(|error| format!("{}: {error}", tls.cert.display()))?;
    let certificates = CertificateDer::pem_slice_iter(&pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("{}: {error}", tls.cert.display()))?;
    if certificates.is_empty() {
        return Err(format!("{}: no certificate in it", tls.cert.display()));
    }
    let key = PrivateKeyDer::from_pem_file(&tls.key).map_err(|error| format!("{}: {error}", tls.key.display()))?;
    // ring, named: with a provider chosen by features, another crate's features could change it
    #[allow(
        deprecated,
        reason = "ring is the provider the build has; rustls advises against it for lack of post-quantum keys"
    )]
    let config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_no_client_auth()
        .with_single_cert(certificates, key)
        .map_err(|error| format!("{}: {error}", tls.key.display()))?;
    let acceptor = |protocol: &[u8]| {
        let mut config = config.clone();
        config.alpn_protocols = vec![protocol.to_vec()];
        TlsAcceptor::from(Arc::new(config))
    };
    Ok(ServerTls {
        postgres: acceptor(POSTGRES_ALPN),
        notebook: acceptor(HTTP_ALPN),
        certificates: pem,
    })
}
