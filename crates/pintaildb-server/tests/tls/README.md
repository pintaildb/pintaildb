Test-only TLS files for `tests/postgres_clients.rs`: a CA (`ca.crt`, its key thrown away) and the certificate and
key it signed for `localhost` and `127.0.0.1` (`server.crt`, `server.key`), valid for 100 years. They protect
nothing: never use them outside these tests.

For `tests/cluster.rs`: `cluster.crt` and `cluster.key`, which every process of the test clusters shows as a server and
as a client, for the name `pintaildb-cluster` and `127.0.0.1`, signed by `cluster-ca.crt`; and the same of another CA
(`other-cluster.crt`, `other-cluster.key`, `other-cluster-ca.crt`), which those processes must refuse.
