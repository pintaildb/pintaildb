//! Runs the fragments of a query on worker processes (`docs/DISTRIBUTED.md` §7). A [`Cluster`] is the coordinator's
//! side: workers register with it, and a connection given it as its workers (`Connection::set_workers`) sends them the
//! fragments of its queries. [`run_worker`] is a worker.
//!
//! Every process serves one Arrow Flight service. Its actions are the control plane ([`wire`]): a worker registers
//! with the coordinator and keeps telling it that it is alive; the coordinator asks a worker to run its share of a
//! cut, and the answer is how that went. Its streams are the data plane: the frames of one partition of an exchange,
//! from the worker that wrote them to the process that reads them, which takes them as it has room. A request that
//! its caller gives up on (the query was interrupted, or the coordinator died) stops what it started.
//!
//! Both sides share a secret, and every call carries it. The connections are not encrypted yet, so both sides listen
//! on loopback addresses only.

mod coordinator;
mod service;
mod stream;
pub mod wire;
mod worker;

pub use coordinator::Cluster;
pub use worker::{WorkerOptions, run_worker};

use pintaildb_common::{Error, ErrorKind, Result};
use std::net::SocketAddr;

/// The shortest secret a cluster takes.
pub const MIN_SECRET_BYTES: usize = 16;

fn check_secret(secret: &str) -> Result<()> {
    if secret.len() < MIN_SECRET_BYTES || !secret.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(Error::new(
            ErrorKind::InvalidConfiguration,
            format!(
                "the cluster secret must be at least {MIN_SECRET_BYTES} printable ASCII characters, without spaces"
            ),
        ));
    }
    Ok(())
}

fn check_loopback(address: SocketAddr) -> Result<()> {
    if !address.ip().is_loopback() {
        return Err(Error::new(
            ErrorKind::InvalidConfiguration,
            format!("{address} is not a loopback address: the connections of a cluster are not encrypted yet"),
        ));
    }
    Ok(())
}

fn io_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Io, message)
}
