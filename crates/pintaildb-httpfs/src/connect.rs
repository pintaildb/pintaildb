//! A TCP connection to a host that may have several addresses, some of which may not answer.
//!
//! An address that never answers must not use up the time of the whole request, so the next address is tried
//! [`NEXT_ADDRESS_AFTER`] later while the earlier ones go on, and the first that connects is used (Happy Eyeballs,
//! RFC 8305). The C++ baseline leaves this to curl, which does the same between IPv4 and IPv6 addresses.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::task::JoinSet;

/// How long an address may take before the next one is tried beside it (the delay RFC 8305 recommends).
const NEXT_ADDRESS_AFTER: Duration = Duration::from_millis(250);

/// A connection to `port` of `host`, by the first of its addresses that answers; the last error if none does.
///
/// It sets no limit on the whole: the caller does.
pub async fn connect(host: &str, port: u16) -> io::Result<TcpStream> {
    let addresses = tokio::net::lookup_host((host, port)).await?.collect();
    first_connected(addresses, TcpStream::connect).await
}

/// What `open` gives for the first of `addresses` it succeeds for. The attempts still going on then are dropped.
async fn first_connected<T, F>(addresses: Vec<SocketAddr>, open: impl Fn(SocketAddr) -> F) -> io::Result<T>
where
    T: Send + 'static,
    F: Future<Output = io::Result<T>> + Send + 'static,
{
    let mut addresses = alternate_families(addresses).into_iter();
    let mut attempts = JoinSet::new();
    let mut last_error = io::Error::new(io::ErrorKind::InvalidInput, "could not resolve to any address");
    loop {
        if let Some(address) = addresses.next() {
            attempts.spawn(open(address));
        }
        let ended = if addresses.len() == 0 {
            attempts.join_next().await
        } else {
            match tokio::time::timeout(NEXT_ADDRESS_AFTER, attempts.join_next()).await {
                Ok(ended) => ended,
                Err(_) => continue,
            }
        };
        match ended {
            Some(Ok(Ok(connected))) => return Ok(connected),
            Some(Ok(Err(error))) => last_error = error,
            Some(Err(error)) => last_error = io::Error::other(error),
            None => return Err(last_error),
        }
    }
}

/// `addresses` with IPv4 and IPv6 taking turns, starting with the family of the first and otherwise in their order:
/// where one family does not work at all, the second attempt is already of the other.
fn alternate_families(addresses: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let first_is_ipv6 = addresses.first().is_some_and(SocketAddr::is_ipv6);
    let (first, second): (Vec<_>, Vec<_>) = addresses
        .into_iter()
        .partition(|address| address.is_ipv6() == first_is_ipv6);
    let (mut first, mut second) = (first.into_iter(), second.into_iter());
    let mut ordered = Vec::with_capacity(first.len() + second.len());
    while first.len() + second.len() > 0 {
        ordered.extend(first.next());
        ordered.extend(second.next());
    }
    ordered
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn run<T>(future: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async { tokio::time::timeout(Duration::from_secs(20), future).await })
            .expect("the attempts end")
    }

    fn addresses(list: &[&str]) -> Vec<SocketAddr> {
        list.iter().map(|address| address.parse().unwrap()).collect()
    }

    /// Connects, except to 192.0.2.0/24 (kept for documentation), which never answers here.
    async fn open(address: SocketAddr) -> io::Result<TcpStream> {
        if address.to_string().starts_with("192.0.2.") {
            std::future::pending::<()>().await;
        }
        TcpStream::connect(address).await
    }

    #[test]
    fn an_address_that_does_not_answer_is_passed_over() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let answering = listener.local_addr().unwrap();
        let start = Instant::now();
        let stream = run(first_connected(vec!["192.0.2.1:80".parse().unwrap(), answering], open)).unwrap();
        assert_eq!(stream.peer_addr().unwrap(), answering);
        assert!(start.elapsed() >= NEXT_ADDRESS_AFTER);
    }

    #[test]
    fn a_slow_address_goes_on_beside_the_next() {
        let connected = run(first_connected(
            addresses(&["192.0.2.1:80", "192.0.2.2:80"]),
            |address| async move {
                if address.to_string() == "192.0.2.2:80" {
                    std::future::pending::<()>().await;
                }
                tokio::time::sleep(NEXT_ADDRESS_AFTER * 2).await;
                Ok(address)
            },
        ));
        assert_eq!(connected.unwrap().to_string(), "192.0.2.1:80");
    }

    #[test]
    fn a_refused_address_is_followed_at_once_and_the_last_error_is_reported() {
        let start = Instant::now();
        let error = run(first_connected(
            addresses(&["192.0.2.1:80", "192.0.2.2:80", "192.0.2.3:80"]),
            |address| async move { Err::<(), _>(io::Error::other(address.to_string())) },
        ))
        .unwrap_err();
        assert_eq!(error.to_string(), "192.0.2.3:80");
        assert!(start.elapsed() < NEXT_ADDRESS_AFTER);
    }

    #[test]
    fn no_address_is_an_error() {
        let error = run(first_connected(Vec::new(), open)).unwrap_err();
        assert_eq!(error.to_string(), "could not resolve to any address");
    }

    #[test]
    fn families_take_turns() {
        assert_eq!(
            alternate_families(addresses(&[
                "[::1]:1",
                "[::2]:1",
                "[::3]:1",
                "127.0.0.1:1",
                "127.0.0.2:1"
            ])),
            addresses(&["[::1]:1", "127.0.0.1:1", "[::2]:1", "127.0.0.2:1", "[::3]:1"])
        );
    }
}
