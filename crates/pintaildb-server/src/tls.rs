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

/// The acceptor of `tls`, and its certificate chain as PEM, which SCRAM channel binding hashes.
pub fn acceptor(tls: &Tls) -> Result<(TlsAcceptor, Vec<u8>), String> {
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
    let mut config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_no_client_auth()
        .with_single_cert(certificates, key)
        .map_err(|error| format!("{}: {error}", tls.key.display()))?;
    config.alpn_protocols = vec![POSTGRES_ALPN.to_vec()];
    Ok((TlsAcceptor::from(Arc::new(config)), pem))
}
