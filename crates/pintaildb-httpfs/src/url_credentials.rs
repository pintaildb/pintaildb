//! Credentials in the URL of a web file, for a client whose database takes none from its clients
//! ([`FileOpener::takes_credentials`]): a user name before the host, the signature of a pre-signed URL (Amazon S3,
//! Google Cloud Storage, Azure's SAS) and an OAuth `access_token`. A parameter that only the server of the file knows for a
//! key cannot be told from any other.

use pintaildb_common::Result;
use pintaildb_common::file_system::{FileOpener, credentials_refused};

/// The parameters of pre-signed URLs and of RFC 6750, in lower case.
const PARAMETERS: [&str; 9] = [
    "x-amz-signature",
    "x-amz-credential",
    "x-amz-security-token",
    "awsaccesskeyid",
    "x-goog-signature",
    "x-goog-credential",
    "googleaccessid",
    "access_token",
    "sig",
];

/// Refuses the http(s) URL `url` if it has credentials and the client of `opener` may not give any. The error does not
/// say the URL.
pub(crate) fn check(url: &str, opener: &dyn FileOpener) -> Result<()> {
    if opener.takes_credentials() {
        return Ok(());
    }
    match credentials(url) {
        Some(what) => Err(credentials_refused(&format!("{what} in a URL"))),
        None => Ok(()),
    }
}

/// What credentials the http(s) URL `url` has.
fn credentials(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let rest = rest.split('#').next().unwrap_or_default();
    let (address, query) = rest.split_once('?').unwrap_or((rest, ""));
    if address
        .split('/')
        .next()
        .is_some_and(|authority| authority.contains('@'))
    {
        return Some("A user name".into());
    }
    let names: Vec<String> = query
        .split(['&', ';'])
        .map(|parameter| parameter.split('=').next().unwrap_or_default())
        // as the server reads it: `X-Amz-Signatur%65` is one too
        .map(|name| crate::s3::url::decode(name).unwrap_or_else(|_| name.to_string()))
        .map(|name| name.to_lowercase())
        .collect();
    names
        .iter()
        // `sig` can be anything, but next to the version of a SAS (`sv`)
        .find(|name| PARAMETERS.contains(&name.as_str()) && (*name != "sig" || names.iter().any(|other| other == "sv")))
        .map(|name| format!("The parameter {name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_in_urls_are_found() {
        for (url, what) in [
            ("https://me:pw@host/x.csv", "A user name"),
            ("http://token@host?a=b", "A user name"),
            (
                "https://b.s3.amazonaws.com/k?X-Amz-Date=1&X-Amz-Signature=abc",
                "The parameter x-amz-signature",
            ),
            ("https://h/k?x-amz-signatur%65=abc", "The parameter x-amz-signature"),
            (
                "https://h/k?AWSAccessKeyId=a&Signature=b",
                "The parameter awsaccesskeyid",
            ),
            (
                "HTTPS://storage.googleapis.com/b/k?X-Goog-Credential=a",
                "The parameter x-goog-credential",
            ),
            (
                "https://a.blob.core.windows.net/c/k?sv=2024&sig=abc",
                "The parameter sig",
            ),
            ("https://h/k?access_token=abc", "The parameter access_token"),
        ] {
            assert_eq!(credentials(url).as_deref(), Some(what), "{url}");
        }
        for url in [
            "https://host/me@home/x.csv",
            "https://host/x.csv?user=a@b",
            "https://host/x.csv?sig=1",
            "https://host/x.csv?signature=painter",
            "https://host/x.csv#access_token=abc",
            "s3://bucket/k?access_token=a",
        ] {
            assert_eq!(credentials(url), None, "{url}");
        }
    }
}
