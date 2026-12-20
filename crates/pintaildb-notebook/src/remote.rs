//! A notebook started over ssh: it answers only on the machine it runs on, so the command line says how to open it on
//! the computer the user sits at.

use std::net::IpAddr;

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
