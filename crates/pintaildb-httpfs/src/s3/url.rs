// Ported from cpp-baseline-httpfs/src/s3/s3_url.cpp and cpp-baseline/src/common/string_util.cpp (`URLEncode`, `URLDecode`), at
// the commit ../cpp-baseline pins (.github/config/extensions/httpfs.cmake) @ rust-port-baseline
//
//! An S3 URL taken apart (`ParsedS3Url`): its bucket and key, and the host and encoded path a request for it goes to,
//! path-style (`host/bucket/key`) or virtual-hosted (`bucket.host/key`). URL parameters (`?s3_region=...`) are
//! C++'s deprecated behaviour, off by default: then a `?` is part of the key. With
//! `s3_enable_deprecated_url_parameters` (and not `s3_url_compatibility_mode`) the query is taken off the key, and
//! may choose a version of the object.

use super::auth::{AuthParams, UrlStyle};
use super::endpoint::Endpoint;
use pintaildb_common::file_system::ObjectVersion;
use pintaildb_common::{Error, ErrorKind, Result};
use std::collections::HashMap;

fn io(message: &str) -> Error {
    Error::new(ErrorKind::Io, message)
}

/// `StringUtil::URLEncode`: everything but `A-Za-z0-9_-~.` percent-encoded, and `/` too when `encode_slash`.
pub fn encode(input: &str, encode_slash: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut result = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'~' | b'.') || (b == b'/' && !encode_slash) {
            result.push(b as char);
        } else {
            result.push('%');
            result.push(HEX[usize::from(b >> 4)] as char);
            result.push(HEX[usize::from(b & 15)] as char);
        }
    }
    result
}

/// `StringUtil::URLDecode` with `+` as a space (`S3Url::Decode`).
pub fn decode(input: &str) -> Result<String> {
    let bytes = input.as_bytes();
    let mut result = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => result.push(b' '),
            b'%' if i + 2 < bytes.len() && bytes[i + 1].is_ascii_hexdigit() && bytes[i + 2].is_ascii_hexdigit() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).expect("ascii");
                result.push(u8::from_str_radix(hex, 16).expect("hex"));
                i += 2;
            }
            b => result.push(b),
        }
        i += 1;
    }
    String::from_utf8(result).map_err(|_| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("Failed to decode string \"{input}\" using URL decoding - decoded value is invalid UTF8"),
        )
    })
}

/// `S3Url::ParseQueryParameters`: the parameters of a URL's query, decoded; one given twice is an error.
pub fn parse_query_parameters(query: &str) -> Result<HashMap<String, String>> {
    let mut result = HashMap::new();
    for parameter in query.split('&') {
        let (key, value) = parameter.split_once('=').unwrap_or((parameter, ""));
        if key.is_empty() {
            continue;
        }
        let key = decode(key)?;
        if result.contains_key(&key) {
            return Err(io(&format!("Duplicate S3 URL query parameter '{key}'")));
        }
        result.insert(key, decode(value)?);
    }
    Ok(result)
}

/// `S3Url::GetDisplayUrl`: `url` as errors show it, without its query where that holds URL parameters.
pub fn display_url<'a>(url: &'a str, params: &AuthParams) -> &'a str {
    if !params.url_parameters {
        return url;
    }
    url.split_once('?').map_or(url, |(url, _)| url)
}

/// `ParsedS3Url`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUrl {
    /// the scheme, as `s3://`
    pub prefix: String,
    pub bucket: String,
    /// the key, without its leading slash
    pub key: String,
    /// the host and port requests go to
    pub host: String,
    /// the encoded path of the object
    pub encoded_path: String,
    /// the encoded path of the bucket (listing), ending in `/`
    pub encoded_bucket_path: String,
    pub use_ssl: bool,
    /// the URL parameters, where they are taken (not part of the key)
    pub query_string: String,
    /// `GetObjectVersion`: the version the URL parameters choose
    pub object_version: Option<ObjectVersion>,
}

impl ParsedUrl {
    /// `S3Url::Parse`.
    pub fn parse(url: &str, params: &AuthParams) -> Result<Self> {
        let prefix = params.route.prefix.to_string();
        let start = url.find("//").map_or(0, |at| at + 2);
        let Some(slash) = url[start..].find('/').map(|at| at + start) else {
            return Err(io("URL needs to contain a '/' after the host"));
        };
        let bucket = url[start..slash].to_string();
        if bucket.is_empty() {
            return Err(io("URL needs to contain a bucket name"));
        }
        // with URL parameters off, the rest is the key, a `?` and all; with them, what follows a `?` is the query
        let mut query_string = String::new();
        let mut key = url[slash..].to_string();
        if params.url_parameters
            && let Some(question) = url.find('?')
            && question + 1 < url.len()
        {
            query_string = url[question + 1..].to_string();
            key = url[slash..question.max(slash)].to_string();
        }
        if key.is_empty() {
            return Err(io("URL needs to contain key"));
        }
        let endpoint = &params.endpoint;
        let mut host = endpoint.authority();
        // the base path, encoded except for the escapes it already has
        let mut encoded_path = String::new();
        let base = endpoint.base_path();
        let mut chars = base.char_indices();
        while let Some((i, c)) = chars.next() {
            if c == '%' && i + 2 < base.len() {
                encoded_path += &base[i..i + 3];
                chars.nth(1);
            } else {
                encoded_path += &encode(c.encode_utf8(&mut [0; 4]), false);
            }
        }
        let vhost = params.style == UrlStyle::VirtualHosted;
        if vhost && endpoint.is_ipv6() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "IPv6 S3 endpoints require path-style URLs",
            ));
        }
        // a bucket with a period cannot be a host name over TLS: path style instead
        let use_path = params.style == UrlStyle::Path || (vhost && endpoint.uses_ssl() && bucket.contains('.'));
        if use_path {
            encoded_path += "/";
            encoded_path += &encode(&bucket, false);
        } else {
            host = Endpoint::parse(&format!("{bucket}.{host}"), endpoint.uses_ssl())?.authority();
        }
        let encoded_bucket_path = if encoded_path.is_empty() {
            "/".to_string()
        } else {
            format!("{encoded_path}/")
        };
        encoded_path += &encode(&key, false);
        let object_version = if query_string.is_empty() {
            None
        } else {
            super::version::parse_object_version(params.route.provider, &mut parse_query_parameters(&query_string)?)?
        };
        Ok(Self {
            prefix,
            bucket,
            key: key[1..].to_string(),
            host,
            encoded_path,
            encoded_bucket_path,
            use_ssl: endpoint.uses_ssl(),
            query_string,
            object_version,
        })
    }

    fn http_url(&self, path: &str, query: &str) -> String {
        let scheme = if self.use_ssl { "https" } else { "http" };
        let mut url = format!("{scheme}://{}{path}", self.host);
        if !query.is_empty() {
            url += "?";
            url += query;
        }
        url
    }

    /// `GetHTTPUrl`: the object's URL.
    pub fn object_url(&self, query: &str) -> String {
        self.http_url(&self.encoded_path, query)
    }

    /// `GetBucketHTTPUrl`: the bucket's URL, for listing.
    pub fn bucket_url(&self, query: &str) -> String {
        self.http_url(&self.encoded_bucket_path, query)
    }
}

/// Where S3 redirected a request, as a bucket that is new or in another region is
/// (`https://bucket.s3.eu-west-1.amazonaws.com/key`): what the request is signed for there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedirectTarget {
    pub host: String,
    /// encoded, as the redirect has it
    pub path: String,
    /// the canonical (sorted, encoded) query
    pub query: String,
}

impl RedirectTarget {
    /// The target of a redirect to `location` of a request of `bucket`, if it is a server that may have the request with
    /// the credentials of `params`: over TLS, one of S3 itself where the store is, in the same partition, and the same
    /// bucket. Other names under `amazonaws.com` are not S3's: machines and services of its customers have them too.
    pub fn of(location: &str, bucket: &str, params: &AuthParams) -> Option<Self> {
        let rest = location
            .get(..8)
            .filter(|scheme| scheme.eq_ignore_ascii_case("https://"))
            .map(|_| &location[8..])?;
        let rest = rest.split('#').next().unwrap_or_default();
        let (address, query) = rest.split_once('?').unwrap_or((rest, ""));
        let (authority, path) = address
            .find('/')
            .map_or((address, "/"), |slash| address.split_at(slash));
        // a user name or another port is not in the name of a server of S3
        let host = authority.to_ascii_lowercase();
        let host = host.strip_suffix(":443").unwrap_or(&host);
        let of_bucket = host
            .strip_prefix(&bucket.to_ascii_lowercase())
            .and_then(|host| host.strip_prefix('.'));
        let (server, has_bucket) = match of_bucket {
            Some(server) => (server, true),
            None => (host, path.strip_prefix('/')?.split('/').next() == Some(bucket)),
        };
        if !has_bucket || s3_partition(server)? != s3_partition(params.endpoint.host())? {
            return None;
        }
        let mut parameters: Vec<(&str, &str)> = query
            .split('&')
            .filter(|parameter| !parameter.is_empty())
            .map(|parameter| parameter.split_once('=').unwrap_or((parameter, "")))
            .collect();
        parameters.sort_unstable();
        let parameters: Vec<String> = parameters
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        Some(Self {
            host: host.to_string(),
            path: path.to_string(),
            query: parameters.join("&"),
        })
    }

    pub fn url(&self) -> String {
        let question = if self.query.is_empty() { "" } else { "?" };
        format!("https://{}{}{question}{}", self.host, self.path, self.query)
    }
}

/// The partition of AWS (its domain) that `host` is a server of S3 in: `s3.amazonaws.com`, `s3.eu-west-1.amazonaws.com`,
/// `s3-eu-west-1.amazonaws.com`, and those with `-fips` and `dualstack`. None for any other host.
fn s3_partition(host: &str) -> Option<&'static str> {
    let (server, partition) = [".amazonaws.com", ".amazonaws.com.cn"]
        .into_iter()
        .find_map(|domain| Some((host.strip_suffix(domain)?, domain)))?;
    let labels: Vec<&str> = server.split('.').collect();
    let region = |label: &str| {
        !label.is_empty()
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    let s3 = match labels.as_slice() {
        ["s3"] => true,
        // the servers of web sites (`s3-website-eu-west-1`) take no signed requests
        [one] => one
            .strip_prefix("s3-")
            .is_some_and(|name| region(name) && !name.starts_with("website")),
        ["s3" | "s3-fips", name] => region(name),
        ["s3" | "s3-fips", "dualstack", name] => region(name),
        _ => false,
    };
    s3.then_some(partition)
}

/// `S3RequestQuery`: parameters encoded and sorted, as sent and as signed.
pub fn query(parameters: &[(&str, &str)]) -> String {
    let mut encoded: Vec<(String, String)> = parameters
        .iter()
        .map(|(name, value)| (encode(name, true), encode(value, true)))
        .collect();
    encoded.sort();
    encoded
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("&")
}

#[cfg(test)]
mod tests {
    use super::super::auth::tests_support::settings;
    use super::*;

    #[test]
    fn url_parameters_come_off_the_key() {
        let mut params = settings(&[("s3_endpoint", "http://localhost:9000"), ("s3_url_style", "path")]);
        let url = ParsedUrl::parse("s3://bucket/a?b.csv?s3_version_id=v1", &params).unwrap();
        assert_eq!(url.key, "a?b.csv?s3_version_id=v1");
        assert_eq!(url.object_version, None);
        params.url_parameters = true;
        let url = ParsedUrl::parse("s3://bucket/a.csv?s3_version_id=v%201&s3_region=x", &params).unwrap();
        assert_eq!(url.key, "a.csv");
        assert_eq!(url.query_string, "s3_version_id=v%201&s3_region=x");
        assert_eq!(url.object_version, Some(ObjectVersion::S3VersionId("v 1".into())));
        assert_eq!(url.object_url(""), "http://localhost:9000/bucket/a.csv");
        assert_eq!(
            display_url("s3://bucket/a.csv?s3_region=x", &params),
            "s3://bucket/a.csv"
        );
        assert_eq!(
            parse_query_parameters("a=1&b&&c=x%3Dy").unwrap(),
            HashMap::from([
                ("a".to_string(), "1".to_string()),
                ("b".to_string(), String::new()),
                ("c".to_string(), "x=y".to_string())
            ])
        );
    }

    #[test]
    fn a_request_follows_s3_to_s3_alone() {
        let aws = settings(&[("s3_region", "us-east-1")]);
        let target = |location: &str| RedirectTarget::of(location, "bucket", &aws);
        for (location, url) in [
            (
                "https://bucket.s3.eu-west-1.amazonaws.com/a%20b?rk=e2c69a31&list-type=2&acl",
                "https://bucket.s3.eu-west-1.amazonaws.com/a%20b?acl=&list-type=2&rk=e2c69a31",
            ),
            (
                "HTTPS://Bucket.S3-us-west-2.amazonaws.com:443/k#part",
                "https://bucket.s3-us-west-2.amazonaws.com/k",
            ),
            (
                "https://s3.dualstack.eu-west-1.amazonaws.com/bucket/k",
                "https://s3.dualstack.eu-west-1.amazonaws.com/bucket/k",
            ),
            ("https://bucket.s3.amazonaws.com", "https://bucket.s3.amazonaws.com/"),
        ] {
            assert_eq!(target(location).map(|target| target.url()).as_deref(), Some(url));
        }
        for location in [
            // without TLS, at another port, with a user name
            "http://bucket.s3.eu-west-1.amazonaws.com/k",
            "https://bucket.s3.eu-west-1.amazonaws.com:8443/k",
            "https://bucket.s3.eu-west-1.amazonaws.com@other.example/k",
            "https://me@bucket.s3.eu-west-1.amazonaws.com/k",
            // another bucket
            "https://other.s3.eu-west-1.amazonaws.com/k",
            "https://bucket.other.s3.eu-west-1.amazonaws.com/k",
            "https://s3.eu-west-1.amazonaws.com/other/bucket/k",
            "https://s3.eu-west-1.amazonaws.com",
            // another partition
            "https://bucket.s3.cn-north-1.amazonaws.com.cn/k",
            // what customers of AWS run, and others by a like name
            "https://ec2-1-2-3-4.compute-1.amazonaws.com/bucket/k",
            "https://bucket.execute-api.eu-west-1.amazonaws.com/k",
            "https://s3-lb.elb.eu-west-1.amazonaws.com/bucket/k",
            "https://bucket.s3-website-us-east-1.amazonaws.com/k",
            "https://bucket.s3.eu-west-1.amazonaws.com.other.example/k",
            "https://bucket.s3.eu-west-1.amazonaws.example/k",
            "https://bucket.xs3.amazonaws.com/k",
            "/k",
            "",
        ] {
            assert_eq!(target(location), None, "{location}");
        }
        // a store that is not S3 has no servers known to be its own
        let other = settings(&[("s3_endpoint", "minio.example")]);
        for location in [
            "https://bucket.minio.example/k",
            "https://bucket.s3.eu-west-1.amazonaws.com/k",
        ] {
            assert_eq!(RedirectTarget::of(location, "bucket", &other), None, "{location}");
        }
    }

    #[test]
    fn encodes_as_cpp() {
        assert_eq!(encode("a b/c+d~e", false), "a%20b/c%2Bd~e");
        assert_eq!(encode("a/b", true), "a%2Fb");
        assert_eq!(decode("a%20b+c%2F").unwrap(), "a b c/");
        assert_eq!(
            query(&[("prefix", "a/b c"), ("list-type", "2")]),
            "list-type=2&prefix=a%2Fb%20c"
        );
    }

    #[test]
    fn urls_are_addressed_by_style() {
        let path = settings(&[("s3_endpoint", "http://localhost:9000/base"), ("s3_url_style", "path")]);
        let url = ParsedUrl::parse("s3://bucket/dir/a b.parquet", &path).unwrap();
        assert_eq!((url.bucket.as_str(), url.key.as_str()), ("bucket", "dir/a b.parquet"));
        assert_eq!(
            url.object_url(""),
            "http://localhost:9000/base/bucket/dir/a%20b.parquet"
        );
        assert_eq!(
            url.bucket_url("list-type=2"),
            "http://localhost:9000/base/bucket/?list-type=2"
        );
        let vhost = settings(&[("s3_endpoint", "minio.local:9000"), ("s3_use_ssl", "false")]);
        let url = ParsedUrl::parse("s3://bucket/k?x", &vhost).unwrap();
        assert_eq!(url.object_url(""), "http://bucket.minio.local:9000/k%3Fx");
        // a dotted bucket over TLS goes path-style
        let tls = settings(&[("s3_endpoint", "minio.local")]);
        let url = ParsedUrl::parse("s3://my.bucket/k", &tls).unwrap();
        assert_eq!(url.object_url(""), "https://minio.local/my.bucket/k");
        for (path, error) in [
            ("s3://bucket", "URL needs to contain a '/' after the host"),
            ("s3:///k", "URL needs to contain a bucket name"),
        ] {
            assert_eq!(
                ParsedUrl::parse(path, &tls).err().unwrap().to_string(),
                format!("IO Error: {error}")
            );
        }
    }
}
