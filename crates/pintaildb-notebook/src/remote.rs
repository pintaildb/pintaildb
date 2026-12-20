//! A notebook opened from another computer: over ssh, as it answers only on the machine it runs on unless told
//! otherwise, or at an address given with `--listen`.

use axum::http::uri::Authority;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

/// Whether a server on `address` answers a request for `host`, its `Host` header. A page of another site that got the
/// browser to send its own name here (DNS rebinding) is refused: a name it controls is neither this machine's loopback
/// name nor an address.
pub(crate) fn answers(address: SocketAddr, host: &str) -> bool {
    if address.ip().is_loopback() {
        let port = address.port();
        return [
            address.to_string(),
            format!("127.0.0.1:{port}"),
            format!("localhost:{port}"),
            format!("[::1]:{port}"),
        ]
        .iter()
        .any(|name| name.eq_ignore_ascii_case(host));
    }
    // on a network, the addresses and ports that lead here are the network's to say
    let Ok(authority) = host.parse::<Authority>() else {
        return false;
    };
    let name = authority.host();
    let bare = name.strip_prefix('[').and_then(|n| n.strip_suffix(']')).unwrap_or(name);
    !host.contains('@') && (name.eq_ignore_ascii_case("localhost") || bare.parse::<IpAddr>().is_ok())
}

/// Whether a request with this `Origin` header, for `host`, was sent by a page of another site. The token refuses those
/// already; this refuses them whatever they know. `null`, which tells no site, is left to the token, as a browser may
/// send it for the notebook's own page, which lets no referrer out.
pub(crate) fn foreign(origin: &str, host: &str) -> bool {
    origin != "null"
        && !origin
            .split_once("://")
            .is_some_and(|(_, from)| from.eq_ignore_ascii_case(host))
}

/// The addresses to reach a server by that listens on `ip`: that one, or for all of them (0.0.0.0) the one this ssh
/// session came to and the one this machine reaches others from.
pub(crate) fn addresses(ip: IpAddr) -> Vec<IpAddr> {
    if !ip.is_unspecified() {
        return vec![ip];
    }
    let ssh = std::env::var("SSH_CONNECTION").ok().and_then(|c| came_to(&c));
    let mut found = Vec::new();
    for address in [ssh, outgoing()].into_iter().flatten() {
        let heard = address.is_ipv4() || ip.is_ipv6();
        if heard && !address.is_loopback() && !found.contains(&address) {
            found.push(address);
        }
    }
    if found.is_empty() {
        found.push(Ipv4Addr::LOCALHOST.into());
    }
    found
}

/// This machine's address in an ssh session, of what `SSH_CONNECTION` says.
fn came_to(connection: &str) -> Option<IpAddr> {
    let address = connection.split_whitespace().nth(2)?.parse::<IpAddr>().ok()?;
    Some(address.to_canonical())
}

/// The address this machine uses towards other networks.
fn outgoing() -> Option<IpAddr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    // only picks the route: connecting a UDP socket sends nothing (192.0.2.1 is for documentation, nobody's)
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    Some(socket.local_addr().ok()?.ip()).filter(|ip| !ip.is_unspecified())
}

/// The `ssh` command that brings `port` to the computer the user connected from, when this runs in an ssh session.
pub(crate) fn tunnel(port: u16) -> Option<String> {
    let connection = std::env::var("SSH_CONNECTION").ok()?;
    let user = std::env::var("USER").or_else(|_| std::env::var("LOGNAME")).ok();
    command(&connection, user.as_deref(), port)
}

/// `connection`: the client's address and port, and this machine's, as sshd gives them in `SSH_CONNECTION`.
fn command(connection: &str, user: Option<&str>, port: u16) -> Option<String> {
    let mut fields = connection.split_whitespace().skip(2);
    // without the network interface of a link-local address, which is this machine's name for it
    let host = fields.next()?.split('%').next()?;
    host.parse::<IpAddr>().ok()?;
    let ssh_port = fields.next()?.parse::<u16>().ok()?;
    let options = if ssh_port == 22 {
        String::new()
    } else {
        format!(" -p {ssh_port}")
    };
    // only a name that a shell takes as it is
    let plain = |name: &&str| {
        !name.is_empty()
            && !name.starts_with('-')
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    };
    let user = user.filter(plain).map(|name| format!("{name}@")).unwrap_or_default();
    // the port is the same on both sides, as the server refuses a request for another one
    Some(format!("ssh -N{options} -L {port}:127.0.0.1:{port} {user}{host}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_answers_to_its_own_names_only() {
        let local = "127.0.0.1:8765".parse().unwrap();
        for host in ["127.0.0.1:8765", "LocalHost:8765", "[::1]:8765"] {
            assert!(answers(local, host), "{host}");
        }
        for host in ["", "localhost", "127.0.0.1:8766", "10.0.0.2:8765", "evil.example:8765"] {
            assert!(!answers(local, host), "{host}");
        }
        for listens in ["10.0.0.2:8765", "0.0.0.0:8765", "[::]:8765"] {
            let address = listens.parse().unwrap();
            // the port can differ: a container's is mapped to another
            for host in [
                "10.0.0.2:8765",
                "10.0.0.2:80",
                "10.0.0.2",
                "localhost:8765",
                "[2001:db8::10]:8765",
            ] {
                assert!(answers(address, host), "{listens}: {host}");
            }
            for host in [
                "",
                "evil.example:8765",
                "10.0.0.2.evil.example",
                "x@10.0.0.2:8765",
                "10.0.0.2:8765/x",
                "[::1",
            ] {
                assert!(!answers(address, host), "{listens}: {host}");
            }
        }
    }

    #[test]
    fn pages_of_other_sites_are_foreign() {
        for origin in ["http://10.0.0.2:8765", "HTTP://10.0.0.2:8765", "null"] {
            assert!(!foreign(origin, "10.0.0.2:8765"), "{origin}");
        }
        for origin in [
            "",
            "http://evil.example",
            "http://10.0.0.2:8766",
            "http://10.0.0.2",
            "10.0.0.2:8765",
        ] {
            assert!(foreign(origin, "10.0.0.2:8765"), "{origin}");
        }
    }

    #[test]
    fn the_addresses_to_open_are_ones_that_lead_here() {
        let one: IpAddr = "10.0.0.2".parse().unwrap();
        assert_eq!(addresses(one), [one]);
        let all = addresses(Ipv4Addr::UNSPECIFIED.into());
        assert!(
            !all.is_empty() && all.iter().all(|a| a.is_ipv4() && !a.is_unspecified()),
            "{all:?}"
        );
        assert_eq!(came_to("192.0.2.7 51034 ::ffff:10.0.0.2 22"), Some(one));
        assert_eq!(came_to("192.0.2.7 51034"), None);
    }

    #[test]
    fn the_command_takes_the_address_the_user_connected_to() {
        let sshd = "192.0.2.7 51034 192.0.2.10 22";
        assert_eq!(
            command(sshd, Some("ana"), 8765).unwrap(),
            "ssh -N -L 8765:127.0.0.1:8765 ana@192.0.2.10"
        );
        assert_eq!(
            command("2001:db8::7 51034 2001:db8::10 2222", Some("ana"), 40123).unwrap(),
            "ssh -N -p 2222 -L 40123:127.0.0.1:40123 ana@2001:db8::10"
        );
        // a name a shell would read otherwise is left out
        for user in [None, Some(""), Some("a b"), Some("$(id)"), Some("-x")] {
            assert_eq!(
                command(sshd, user, 8765).unwrap(),
                "ssh -N -L 8765:127.0.0.1:8765 192.0.2.10"
            );
        }
        for wrong in [
            "",
            "192.0.2.7 51034",
            "a b c 22",
            "192.0.2.7 1 192.0.2.10 x",
            "192.0.2.7 1 ;id 22",
        ] {
            assert_eq!(command(wrong, Some("ana"), 8765), None, "{wrong}");
        }
    }
}
