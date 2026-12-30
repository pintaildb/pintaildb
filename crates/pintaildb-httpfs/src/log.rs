// Ported from cpp-baseline/src/logging/log_types.cpp (`HTTPLogType::ConstructLogMessage`), cpp-baseline/src/main/http/
// http_util.cpp (`HTTPUtil::LogRequest`) and cpp-baseline-httpfs/src/http/httpfs.cpp (`HTTPFSUtil::LogRequest`)
// @ rust-port-baseline

//! The `HTTP` log entries of the requests the client sends: one per attempt, as `HTTPLogType::ConstructLogMessage`
//! writes them, with header values, user info and query strings redacted unless `redact_http_logs` is off.

use crate::client::{Method, RequestError, Response};
use pintaildb_common::types::{LogicalType, Timestamp};
use pintaildb_common::value::{Value, ValueData};
use std::time::{Duration, SystemTime};

/// `HTTPLogType::REDACTED_VALUE`.
pub(crate) const REDACTED: &str = "redacted";

/// `HTTPRequestHeaderAllowList`: the request headers whose values are logged when logs are redacted.
const REQUEST_HEADERS: &[&str] = &[
    "accept",
    "accept-charset",
    "accept-encoding",
    "accept-language",
    "connection",
    "content-encoding",
    "content-language",
    "content-length",
    "content-type",
    "date",
    "expect",
    "if-modified-since",
    "if-unmodified-since",
    "max-forwards",
    "range",
    "te",
    "trailer",
    "upgrade",
    "user-agent",
    "cache-control",
    "transfer-encoding",
    "x-amz-date",
    "x-amz-request-payer",
    "x-amz-server-side-encryption",
    "x-amz-target",
];

/// `HTTPResponseHeaderAllowList`.
const RESPONSE_HEADERS: &[&str] = &[
    "accept",
    "accept-encoding",
    "accept-ranges",
    "allow",
    "connection",
    "content-encoding",
    "content-language",
    "content-length",
    "content-range",
    "content-type",
    "date",
    "last-modified",
    "retry-after",
    "server",
    "trailer",
    "upgrade",
    "vary",
    "cache-control",
    "expires",
    "transfer-encoding",
    "x-amz-bucket-region",
    "x-amz-server-side-encryption",
];

/// One attempt of a request, as it is logged.
pub struct Attempt<'a> {
    pub method: Method,
    pub url: &'a str,
    /// what was sent, the client's own `User-Agent` first
    pub headers: &'a [(String, String)],
    /// the wall clock when it was sent
    pub start: SystemTime,
    pub duration: Duration,
    pub body_length: u64,
    pub outcome: Result<&'a Response, &'a RequestError>,
}

/// `CreateHTTPHeadersValue`: a `MAP(VARCHAR, VARCHAR)` of `headers`, the values of those not in `allowed` redacted.
fn headers_value(headers: &[(String, String)], allowed: &[&str], redact: bool) -> Value {
    let entries = headers
        .iter()
        .map(|(name, value)| {
            let allow = !redact || allowed.iter().any(|allowed| allowed.eq_ignore_ascii_case(name));
            Value::struct_value(vec![
                ("key".to_string(), Value::varchar(name.as_str())),
                (
                    "value".to_string(),
                    Value::varchar(if allow { value.as_str() } else { REDACTED }),
                ),
            ])
        })
        .collect();
    Value::new(
        LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR),
        ValueData::List(entries),
    )
    .expect("a MAP of VARCHAR to VARCHAR")
}

/// `BuildLogURL`: `url`, its user info and its query string or fragment redacted where logs are.
pub fn log_url(url: &str, redact: bool) -> String {
    if !redact {
        return url.to_string();
    }
    // `proto_host_port` ends where the path starts
    let authority_start = url.find("://").map_or(0, |at| at + 3);
    let path_start = url[authority_start..]
        .find('/')
        .map_or(url.len(), |at| authority_start + at);
    let (proto_host_port, path) = url.split_at(path_start);
    let mut result = String::with_capacity(url.len());
    match proto_host_port.rfind('@') {
        Some(at) => {
            let scheme_end = proto_host_port.find("://").map_or(0, |at| at + 3);
            result.push_str(&proto_host_port[..scheme_end]);
            result.push_str(REDACTED);
            result.push_str(&proto_host_port[at..]);
        }
        None => result.push_str(proto_host_port),
    }
    match path.find(['?', '#']) {
        Some(end) => {
            result.push_str(&path[..=end]);
            result.push_str(REDACTED);
        }
        None => result.push_str(path),
    }
    result
}

/// `EnumUtil::ToString(HTTPStatusCode)`, or the number of a status it has no name for (`HTTPStatusToLogString`).
pub fn status_name(status: u16) -> String {
    let name = match status {
        306 => "unused".to_string(),
        414 => "UriTooLong".to_string(),
        418 => "ImATeapot".to_string(),
        505 => "HttpVersionNotSupported".to_string(),
        status => match crate::status::status_message(status) {
            "Unknown" => return status.to_string(),
            message => message
                .split(' ')
                .map(|word| {
                    let word: String = word.chars().filter(char::is_ascii_alphanumeric).collect();
                    let mut chars = word.chars();
                    chars
                        .next()
                        .map(|first| first.to_ascii_uppercase().to_string() + chars.as_str())
                        .unwrap_or_default()
                })
                .collect(),
        },
    };
    format!("{name}_{status}")
}

/// What a log entry of an Azure request hides (`HttpLoggingPolicy` of the azure extension): the values of these URL
/// parameters and headers, and nothing else.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NamedRedaction {
    /// as the URL has them
    pub query_parameters: Vec<String>,
    /// lower case
    pub headers: Vec<String>,
}

/// `RedactUrlQueryParams`.
fn hide_query_parameters(url: &str, names: &[String]) -> String {
    let Some((base, query)) = url.split_once('?').filter(|_| !names.is_empty()) else {
        return url.to_string();
    };
    let shown: Vec<String> = query
        .split('&')
        .filter(|parameter| !parameter.is_empty())
        .map(|parameter| match parameter.split_once('=') {
            Some((name, _)) if names.iter().any(|hidden| hidden == name) => format!("{name}=REDACTED"),
            _ => parameter.to_string(),
        })
        .collect();
    format!("{base}?{}", shown.join("&"))
}

/// `HttpLoggingPolicy::LogRequest`: [`message`] with header names in lower case, hiding what `redaction` names.
pub fn message_hiding(attempt: &Attempt<'_>, redaction: &NamedRedaction) -> String {
    let headers = |headers: &[(String, String)]| -> Vec<(String, String)> {
        headers
            .iter()
            .map(|(name, value)| {
                let name = name.to_lowercase();
                let hidden = redaction.headers.contains(&name);
                (name, if hidden { "REDACTED".to_string() } else { value.clone() })
            })
            .collect()
    };
    let response = attempt.outcome.map(|response| Response {
        headers: headers(&response.headers),
        // a log entry has none of it
        body: bytes::Bytes::new(),
        ..response.clone()
    });
    message(
        &Attempt {
            url: &hide_query_parameters(attempt.url, &redaction.query_parameters),
            headers: &headers(attempt.headers),
            outcome: response.as_ref().map_err(|error| *error),
            ..*attempt
        },
        false,
    )
}

/// `HTTPLogType::ConstructLogMessage`, with `HTTPFSUtil::LogRequest`'s customer key redacted even where logs are not.
pub fn message(attempt: &Attempt<'_>, redact: bool) -> String {
    let headers: Vec<(String, String)> = attempt
        .headers
        .iter()
        .map(|(name, value)| {
            let value = if name.eq_ignore_ascii_case("x-amz-server-side-encryption-customer-key") {
                REDACTED.to_string()
            } else {
                value.clone()
            };
            (name.clone(), value)
        })
        .collect();
    let start = attempt
        .start
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| i64::try_from(since.as_micros()).unwrap_or(i64::MAX));
    let request = Value::struct_value(vec![
        ("type".to_string(), Value::varchar(attempt.method.name())),
        ("url".to_string(), Value::varchar(log_url(attempt.url, redact))),
        ("headers".to_string(), headers_value(&headers, REQUEST_HEADERS, redact)),
        ("start_time".to_string(), Value::timestamp(Timestamp(start))),
        (
            "duration_ms".to_string(),
            Value::bigint(i64::try_from(attempt.duration.as_millis()).unwrap_or(i64::MAX)),
        ),
        (
            "duration_us".to_string(),
            Value::bigint(i64::try_from(attempt.duration.as_micros()).unwrap_or(i64::MAX)),
        ),
        (
            "request_body_length".to_string(),
            if attempt.body_length == 0 {
                Value::null(LogicalType::UBIGINT)
            } else {
                Value::ubigint(attempt.body_length)
            },
        ),
    ]);
    let response = match attempt.outcome {
        Ok(response) => Value::struct_value(vec![
            ("status".to_string(), Value::varchar(status_name(response.status))),
            (
                "reason".to_string(),
                Value::varchar(crate::status::status_message(response.status)),
            ),
            (
                "headers".to_string(),
                headers_value(&response.headers, RESPONSE_HEADERS, redact),
            ),
        ]),
        // `HTTPResponse::GetRequestError`: a request that got no answer has the status `INVALID`
        Err(error) => Value::struct_value(vec![
            ("status".to_string(), Value::varchar("INVALID")),
            ("reason".to_string(), Value::varchar(error.0.as_str())),
            ("headers".to_string(), headers_value(&[], RESPONSE_HEADERS, redact)),
        ]),
    };
    Value::struct_value(vec![
        ("request".to_string(), request),
        ("response".to_string(), response),
    ])
    .try_to_string()
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_redacted_as_cpp_redacts_them() {
        assert_eq!(
            log_url("https://user:pass@example.com/a/b?x=1#f", true),
            "https://redacted@example.com/a/b?redacted"
        );
        assert_eq!(
            log_url("http://example.com/a#frag", true),
            "http://example.com/a#redacted"
        );
        assert_eq!(log_url("http://example.com", true), "http://example.com");
        assert_eq!(
            log_url("https://user:pass@example.com/a?x=1", false),
            "https://user:pass@example.com/a?x=1"
        );
    }

    #[test]
    fn named_query_parameters_are_hidden() {
        let names = ["sig".to_string()];
        assert_eq!(
            hide_query_parameters("https://a/b?sv=1&sig=abc%3D&&flag&sigx=2", &names),
            "https://a/b?sv=1&sig=REDACTED&flag&sigx=2"
        );
        assert_eq!(hide_query_parameters("https://a/b", &names), "https://a/b");
        assert_eq!(hide_query_parameters("https://a/b?sig=1", &[]), "https://a/b?sig=1");
    }

    #[test]
    fn statuses_are_named_as_the_enum_names_them() {
        assert_eq!(status_name(200), "OK_200");
        assert_eq!(status_name(203), "NonAuthoritativeInformation_203");
        assert_eq!(status_name(226), "IMUsed_226");
        assert_eq!(status_name(306), "unused_306");
        assert_eq!(status_name(404), "NotFound_404");
        assert_eq!(status_name(418), "ImATeapot_418");
        assert_eq!(status_name(505), "HttpVersionNotSupported_505");
        assert_eq!(status_name(599), "599");
    }

    #[test]
    fn header_values_are_redacted_unless_allowed() {
        let headers = vec![
            ("aUtHoRiZaTiOn".to_string(), "secret".to_string()),
            ("AcCePt".to_string(), "text/csv".to_string()),
            (
                "x-amz-server-side-encryption-customer-key".to_string(),
                "key".to_string(),
            ),
        ];
        let response = Response {
            status: 206,
            headers: vec![("etag".to_string(), "\"abc\"".to_string())],
            body: bytes::Bytes::new(),
            url: String::new(),
            reason: String::new(),
            throttled_retries: 0,
        };
        let attempt = Attempt {
            method: Method::Get,
            url: "https://example.com/f?sig=1",
            headers: &headers,
            start: SystemTime::UNIX_EPOCH,
            duration: Duration::from_micros(1500),
            body_length: 0,
            outcome: Ok(&response),
        };
        let redacted = message(&attempt, true);
        assert!(redacted.contains("aUtHoRiZaTiOn=redacted"), "{redacted}");
        assert!(redacted.contains("AcCePt=text/csv"), "{redacted}");
        assert!(redacted.contains("etag=redacted"), "{redacted}");
        assert!(redacted.contains("https://example.com/f?redacted"), "{redacted}");
        assert!(redacted.contains("'duration_ms': 1, 'duration_us': 1500"), "{redacted}");
        assert!(redacted.contains("'status': PartialContent_206"), "{redacted}");
        let plain = message(&attempt, false);
        assert!(plain.contains("aUtHoRiZaTiOn=secret"), "{plain}");
        assert!(
            plain.contains("x-amz-server-side-encryption-customer-key=redacted"),
            "{plain}"
        );
    }
}
