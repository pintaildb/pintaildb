//! Runs the fragments of a query on worker processes (`docs/DISTRIBUTED.md` §7). A [`Cluster`] is the coordinator's
//! side: workers register with it, and a connection given it as its workers (`Connection::set_workers`) sends them the
//! fragments of the queries the cost model finds worth it ([`Cluster::set_profile`]). `pintaildb-server` is one with a
//! `[cluster]` section. [`run_worker`] is a worker.
//!
//! Every process serves one Arrow Flight service. Its actions are the control plane ([`wire`]): a worker registers
//! with the coordinator and keeps telling it that it is alive; the coordinator asks a worker to run its share of a
//! cut, and the answer is how that went. Its streams are the data plane: the frames of one partition of an exchange,
//! from the worker that wrote them to the process that reads them, which takes them as it has room. A request that
//! its caller gives up on (the query was interrupted, or the coordinator died) stops what it started.
//!
//! Both sides share a secret, which every call carries, and with TLS each shows the other a certificate of the
//! cluster's CA ([`TlsFiles`]). Without TLS, both listen on loopback addresses only.

mod coordinator;
mod objects;
mod security;
mod service;
mod stream;
pub mod wire;
mod worker;

pub use coordinator::Cluster;
pub use pintaildb_core::optimizer::distribute_cost::ClusterProfile;
pub use security::{MIN_SECRET_BYTES, SecurityOptions, TlsFiles};
pub use worker::{WorkerLimits, WorkerOptions, run_worker};

use pintaildb_common::{Error, ErrorKind};

fn io_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Io, message)
}
