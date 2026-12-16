// Ported from cpp-baseline-httpfs/src/s3/s3_endpoint.cpp and cpp-baseline-httpfs/src/include/s3/s3_endpoint.hpp, at the commit
// ../cpp-baseline pins (.github/config/extensions/httpfs.cmake) @ rust-port-baseline
//
//! `NormalizedS3Endpoint`: an S3 endpoint as `s3_endpoint` or a secret's `ENDPOINT` gives it (`host`, `host:port`,
//! `http(s)://host:port/base/path`, `[ipv6]:port`), parsed and checked once, so that routing and signing agree.

use pintaildb_common::{Error, ErrorKind, Result};

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

/// `NormalizedS3Endpoint`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Endpoint {
    host: String,
    port: Option<u16>,
    https: bool,
    ipv6: bool,
    /// the request path prefix, without its trailing slashes
    base_path: String,
}

fn is_ipv4(address: &str) -> bool {
    let parts: Vec<&str> = address.split('.').collect();
    parts.len() == 4
        && parts.iter().all(|part| {
            !part.is_empty()
                && part.len() <= 3
                && part.bytes().all(|b| b.is_ascii_digit())
                && part.parse::<u32>().is_ok_and(|value| value <= 255)
        })
}

/// `IsValidIPv6Section`: the groups of one side of a `::`, counted into `groups`.
fn ipv6_section(section: &str, allow_ipv4: bool, groups: &mut usize) -> bool {
    if section.is_empty() {
        return true;
    }
    let parts: Vec<&str> = section.split(':').collect();
    for (i, group) in parts.iter().enumerate() {
        if group.is_empty() {
            return false;
        }
        if group.contains('.') {
            if !allow_ipv4 || i + 1 != parts.len() || !is_ipv4(group) {
                return false;
            }
            *groups += 2;
        } else {
            if group.len() > 4 || !group.bytes().all(|b| b.is_ascii_hexdigit()) {
                return false;
            }
            *groups += 1;
        }
    }
    true
}

/// `IsValidIPv6Address`.
fn is_ipv6(address: &str) -> bool {
    if address.is_empty() || address.contains('%') {
        return false;
    }
    let mut groups = 0;
    match address.find("::") {
        None => ipv6_section(address, true, &mut groups) && groups == 8,
        Some(at) => {
            if address[at + 2..].contains("::") {
                return false;
            }
            ipv6_section(&address[..at], false, &mut groups)
                && ipv6_section(&address[at + 2..], true, &mut groups)
                && groups < 8
        }
    }
}

/// `ValidateEndpointHost`.
fn check_host(host: &str) -> Result<()> {
    if host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.' || b == b'_')
    {
        Ok(())
    } else {
        Err(invalid("Invalid S3 endpoint host"))
    }
}

/// `ValidateEndpointBasePath`: checked, and without its trailing slashes.
fn check_base_path(path: &str) -> Result<String> {
    let bytes = path.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\\' {
            return Err(invalid("S3 endpoint paths cannot contain backslashes"));
        }
        if b == b'%' && (i + 2 >= bytes.len() || !bytes[i + 1].is_ascii_hexdigit() || !bytes[i + 2].is_ascii_hexdigit())
        {
            return Err(invalid("S3 endpoint paths contain an invalid percent escape"));
        }
    }
    if path.split('/').any(|segment| segment == "." || segment == "..") {
        return Err(invalid("S3 endpoint paths cannot contain '.' or '..' segments"));
    }
    Ok(path.trim_end_matches('/').to_string())
}

/// `ParseEndpointPort`.
fn parse_port(port: &str) -> Result<u16> {
    if port.is_empty() {
        return Err(invalid("S3 endpoint port cannot be empty"));
    }
    match port.parse::<u32>() {
        Ok(value) if port.bytes().all(|b| b.is_ascii_digit()) && (1..=65535).contains(&value) => Ok(value as u16),
        _ => Err(invalid(format!("Invalid S3 endpoint port '{port}'"))),
    }
}

impl Endpoint {
    /// `NormalizedS3Endpoint::Parse`: `https` unless the endpoint names its scheme or `use_ssl` is false.
    pub fn parse(endpoint: &str, use_ssl: bool) -> Result<Self> {
        let mut result = Self {
            https: use_ssl,
            ..Self::default()
        };
        let input = endpoint.trim();
        if input.is_empty() {
            return Ok(result);
        }
        if input.contains('?') || input.contains('#') {
            return Err(invalid("S3 endpoints cannot contain a query string or fragment"));
        }
        let mut authority_start = 0;
        let first_slash = input.find('/');
        if let Some(scheme_end) = input.find("://")
            && first_slash.is_none_or(|slash| scheme_end < slash)
        {
            let scheme = input[..scheme_end].to_lowercase();
            result.https = match scheme.as_str() {
                "http" => false,
                "https" => true,
                _ => return Err(invalid(format!("Unsupported S3 endpoint scheme '{scheme}'"))),
            };
            authority_start = scheme_end + 3;
        }
        let path_start = input[authority_start..].find('/').map(|at| at + authority_start);
        let authority = &input[authority_start..path_start.unwrap_or(input.len())];
        if authority.is_empty() {
            return Err(invalid("S3 endpoint authority cannot be empty"));
        }
        if authority.contains('@') {
            return Err(invalid("S3 endpoints cannot contain user information"));
        }
        if let Some(rest) = authority.strip_prefix('[') {
            let bracket = rest.find(']');
            let Some(bracket) = bracket.filter(|&at| at > 0 && is_ipv6(&rest[..at])) else {
                return Err(invalid("Invalid bracketed IPv6 S3 endpoint"));
            };
            result.host = rest[..bracket].to_lowercase();
            result.ipv6 = true;
            let after = &rest[bracket + 1..];
            if !after.is_empty() {
                let Some(port) = after.strip_prefix(':') else {
                    return Err(invalid("Invalid bracketed IPv6 S3 endpoint authority"));
                };
                result.port = Some(parse_port(port)?);
            }
        } else {
            match authority.split_once(':') {
                Some((host, port)) => {
                    if port.contains(':') {
                        return Err(invalid("IPv6 S3 endpoints must use brackets"));
                    }
                    result.host = host.to_string();
                    result.port = Some(parse_port(port)?);
                }
                None => result.host = authority.to_string(),
            }
            if result.host.is_empty() {
                return Err(invalid("S3 endpoint host cannot be empty"));
            }
            check_host(&result.host)?;
            result.host = result.host.to_lowercase();
        }
        if let Some(start) = path_start {
            result.base_path = check_base_path(&input[start..])?;
        }
        Ok(result)
    }

    pub fn is_empty(&self) -> bool {
        self.host.is_empty()
    }

    pub fn is_ipv6(&self) -> bool {
        self.ipv6
    }

    pub fn uses_ssl(&self) -> bool {
        self.https
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn base_path(&self) -> &str {
        &self.base_path
    }

    /// `IsDefaultPort`.
    pub fn is_default_port(&self) -> bool {
        self.port.is_none_or(|port| port == if self.https { 443 } else { 80 })
    }

    /// `GetAuthority`: the host, bracketed if IPv6, and the port unless it is the scheme's.
    pub fn authority(&self) -> String {
        let mut result = if self.ipv6 {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if let Some(port) = self.port
            && !self.is_default_port()
        {
            result += &format!(":{port}");
        }
        result
    }

    /// `SetHost`.
    pub fn set_host(&mut self, host: &str) -> Result<()> {
        if host.is_empty() {
            return Err(invalid("S3 endpoint host cannot be empty"));
        }
        check_host(host)?;
        self.host = host.to_lowercase();
        self.ipv6 = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Endpoint;

    #[test]
    fn endpoints_are_normalized() {
        let e = Endpoint::parse("  HTTP://MinIO.local:9000/base/path/ ", true).unwrap();
        assert_eq!(
            (e.host(), e.uses_ssl(), e.base_path()),
            ("minio.local", false, "/base/path")
        );
        assert_eq!(e.authority(), "minio.local:9000");
        let e = Endpoint::parse("s3.amazonaws.com:443", true).unwrap();
        assert_eq!(e.authority(), "s3.amazonaws.com");
        assert!(e.is_default_port());
        let e = Endpoint::parse("[::1]:9000", false).unwrap();
        assert!(e.is_ipv6());
        assert_eq!(e.authority(), "[::1]:9000");
        assert!(Endpoint::parse("", true).unwrap().is_empty());
        for (input, error) in [
            ("ftp://host", "Unsupported S3 endpoint scheme 'ftp'"),
            ("host?x=1", "S3 endpoints cannot contain a query string or fragment"),
            ("user@host", "S3 endpoints cannot contain user information"),
            ("::1", "IPv6 S3 endpoints must use brackets"),
            ("host:0", "Invalid S3 endpoint port '0'"),
            ("host:", "S3 endpoint port cannot be empty"),
            ("host/a/../b", "S3 endpoint paths cannot contain '.' or '..' segments"),
            ("ho st", "Invalid S3 endpoint host"),
            ("[zz]", "Invalid bracketed IPv6 S3 endpoint"),
        ] {
            let message = Endpoint::parse(input, true).err().unwrap().to_string();
            assert!(message.contains(error), "{input}: {message}");
        }
    }
}
