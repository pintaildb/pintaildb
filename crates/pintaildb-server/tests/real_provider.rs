//! The Flight SQL half of `tools/oidc_acceptance/run.sh`: logins with the tokens of a real OIDC provider (Keycloak),
//! against a server the script started. Ignored by `cargo test`; the script runs it with `--ignored` and gives it, in
//! the environment:
//!
//! - `PINTAILDB_FLIGHT`: the server's Flight SQL address, as `localhost:<port>` (TLS, with the test CA);
//! - `PINTAILDB_CA`: the CA certificate's path;
//! - `LISTED_TOKEN`: a token of a user `[[users]]` lists, who may open `sales` and `hr`;
//! - `CLAIMED_TOKEN`: a token of a user `[[users]]` lacks, whose `databases_claim` lists `sales` only.

use arrow_flight::sql::client::FlightSqlServiceClient;
use futures::TryStreamExt;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint};

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set: run tools/oidc_acceptance/run.sh"))
}

/// A client of the server that sends `token` as the bearer token of every call, and `database` as its database.
async fn client(token: &str, database: &str) -> FlightSqlServiceClient<Channel> {
    let ca = Certificate::from_pem(std::fs::read(env("PINTAILDB_CA")).unwrap());
    let channel = Endpoint::from_shared(format!("https://{}", env("PINTAILDB_FLIGHT")))
        .unwrap()
        .tls_config(ClientTlsConfig::new().ca_certificate(ca).domain_name("localhost"))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut client = FlightSqlServiceClient::new(channel);
    client.set_token(token.to_string());
    client.set_header("database", database);
    client
}

/// The rows `sql` gives, or the error.
async fn rows(client: &mut FlightSqlServiceClient<Channel>, sql: &str) -> Result<usize, String> {
    let info = client.execute(sql.into(), None).await.map_err(|e| e.to_string())?;
    let mut rows = 0;
    for endpoint in info.endpoint {
        let stream = client
            .do_get(endpoint.ticket.unwrap())
            .await
            .map_err(|e| e.to_string())?;
        let batches: Vec<_> = stream.try_collect().await.map_err(|e| e.to_string())?;
        rows += batches.iter().map(|batch| batch.num_rows()).sum::<usize>();
    }
    Ok(rows)
}

#[tokio::test]
#[ignore = "needs a real OIDC provider: tools/oidc_acceptance/run.sh runs it"]
async fn flight_takes_the_tokens_of_a_real_provider() {
    let listed = env("LISTED_TOKEN");
    let claimed = env("CLAIMED_TOKEN");
    for database in ["sales", "hr"] {
        let mut session = client(&listed, database).await;
        assert_eq!(rows(&mut session, "SELECT 1").await, Ok(1), "listed user on {database}");
    }
    let mut sales = client(&claimed, "sales").await;
    assert_eq!(rows(&mut sales, "SELECT 1").await, Ok(1), "claimed user on sales");
    let mut hr = client(&claimed, "hr").await;
    let refused = rows(&mut hr, "SELECT 1").await.unwrap_err();
    assert!(refused.contains("may not open"), "{refused}");
    // a token whose signature was changed is refused
    let mut parts: Vec<String> = listed.split('.').map(str::to_string).collect();
    let signature = parts.pop().unwrap();
    let flipped = if signature.starts_with('A') { "B" } else { "A" };
    parts.push(format!("{flipped}{}", &signature[1..]));
    let mut forged = client(&parts.join("."), "sales").await;
    let refused = rows(&mut forged, "SELECT 1").await.unwrap_err();
    assert!(refused.contains("signature"), "{refused}");
}
