Test-only TLS files for `tests/postgres_clients.rs`: a CA (`ca.crt`, its key thrown away) and the certificate and
key it signed for `localhost` and `127.0.0.1` (`server.crt`, `server.key`), valid for 100 years. They protect
nothing: never use them outside these tests.
