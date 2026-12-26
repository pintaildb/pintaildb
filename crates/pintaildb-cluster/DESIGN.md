# pintaildb-cluster: design

For people working on the crate. To use it, see [`README.md`](README.md).

Runs the fragments of a query on worker processes. The design is in `docs/DISTRIBUTED.md` §7.

| File | What it holds |
|---|---|
| `src/lib.rs` | What the crate is, and its modules |
| `src/coordinator.rs` | `Cluster`: the workers that registered, which of them runs which fragment, and one run of a cut |
| `src/worker.rs` | `run_worker`: a worker process, which registers, runs its share of a cut and keeps what it wrote until it is read |
| `src/service.rs` | The Flight service both sides serve, which checks the secret of every call, and its client |
| `src/objects.rs` | The rights to read remote files that a session gives the workers, and whether a worker finds a server as the session does |
| `src/security.rs` | The secret every call carries, and TLS, where each side shows a certificate of the cluster's CA |
| `src/stream.rs` | The frames of an exchange between processes: `serve` gives them, `pump` takes them |
| `src/wire.rs` | The messages of the control plane and the ticket of a stream |

The tests that start worker processes are in `crates/pintaildb-server/tests/cluster.rs`, next to the binary they run
(`pintaildb-server worker`).
