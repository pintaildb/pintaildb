//! Test files that download from a public server. Its address can be slow or refuse requests for a while, which says
//! nothing about the engine: a file of this list that ran out of time, or whose request was refused, is tried once more
//! at the end of the run, and one that ran out of time shows its last HTTP requests. No other file is. Without the
//! internet, the files of this list are left out.

use std::fmt::Write as _;
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

/// The files of `known_passing.txt` that download, relative to the C++ baseline checkout.
const FILES: &[&str] = &[
    "test/sql/attach/remote_file_concurrently.test",
    "test/sql/copy/csv/unquoted_escape/human_eval.test",
    READS_THE_LOG,
    "test/sql/storage/compression/bitpacking/bitpacking_size_calculation.test",
    "test/sql/storage/external_file_cache/internal_issue_10700.test",
];

/// The one of [`FILES`] that looks at the engine's own log of HTTP requests: it is left as the file sets it.
const READS_THE_LOG: &str = "test/sql/logging/http_request_log_redaction.test";

/// How the message of a file that was killed at the time limit starts.
pub const TIMED_OUT: &str = "timed out after";

/// Prints each HTTP request when its answer is there, before the wait that a `Retry-After` asks for: the parent has
/// them also when it has to kill the worker.
pub const LOG_REQUESTS: &str = "CALL enable_logging('HTTP', storage='stdout')";

/// How the reason starts for which a file is left out because there is no internet.
pub const NO_INTERNET: &str = "no internet";

/// What the files of this list download from: one that answers is enough to say that there is an internet.
const SERVERS: [&str; 2] = ["github.com:443", "raw.githubusercontent.com:443"];

/// What an error says when a server is busy or can't be reached, which another try may not meet.
const REFUSED: [&str; 8] = [
    "(HTTP 429",
    "(HTTP 500",
    "(HTTP 502",
    "(HTTP 503",
    "(HTTP 504",
    "Could not establish connection",
    "SSL connection failed",
    "Failed to read connection",
];

/// How many requests the message of a file shows.
const SHOWN: usize = 10;

pub fn is_download(file: &str) -> bool {
    FILES.contains(&file)
}

/// Whether the requests of `file` are printed with [`LOG_REQUESTS`].
pub fn prints_requests(file: &str) -> bool {
    is_download(file) && file != READS_THE_LOG
}

/// Whether the outcome of `file` may be the server's fault, so that it is tried again.
pub fn is_tried_again(file: &str, error: &str) -> bool {
    is_download(file) && (error.starts_with(TIMED_OUT) || REFUSED.iter().any(|refused| error.contains(refused)))
}

/// Whether one of the servers takes a connection.
pub fn has_internet() -> bool {
    SERVERS.iter().any(|server| {
        let addresses = server.to_socket_addrs().into_iter().flatten();
        addresses
            .take(4)
            .any(|address| TcpStream::connect_timeout(&address, Duration::from_secs(5)).is_ok())
    })
}

/// The last requests in `output`, what a worker printed with [`LOG_REQUESTS`]: when, what, the status, how long it
/// took and the wait the server asked for.
pub fn last_requests(output: &str) -> String {
    let requests: Vec<String> = output.lines().filter_map(request).collect();
    if requests.is_empty() {
        return "no HTTP request was answered".into();
    }
    let shown = &requests[requests.len().saturating_sub(SHOWN)..];
    let mut text = format!("the last {} of {} answered HTTP requests:", shown.len(), requests.len());
    for request in shown {
        let _ = write!(text, "\n  {request}");
    }
    text
}

/// One line of the log of requests in short; `None` for any other line.
fn request(line: &str) -> Option<String> {
    let (request, response) = line.split_once("{'request': ")?.1.split_once("'response': ")?;
    let started = value(request, "'start_time': ")?;
    let mut text = format!(
        "{started} {} {}",
        value(request, "'type': ")?,
        value(request, "'url': ")?
    );
    if let Some(range) = value(request, "Range=") {
        let _ = write!(text, " {range}");
    }
    let status = value(response, "'status': ").unwrap_or("no answer");
    let _ = write!(text, ": {status}");
    if let Some(duration) = value(request, "'duration_ms': ") {
        let _ = write!(text, " in {duration} ms");
    }
    // the names of headers come as the server writes them
    let name = "retry-after=";
    if let Some(at) = response.to_ascii_lowercase().find(name) {
        let wait = value(&response[at..], &response[at..at + name.len()])?;
        let _ = write!(text, ", Retry-After: {wait}");
    }
    Some(text)
}

/// The value after `key`, without its quotes.
fn value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let rest = &text[text.find(key)? + key.len()..];
    match rest.strip_prefix('\'') {
        Some(quoted) => quoted.split('\'').next(),
        None => rest.split([',', '}']).next(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOGGED: &str = "4\tCONNECTION\t0\t2\t2\t\t2026-12-25 11:41:34.906966+00\tHTTP\tDEBUG\t\"{'request': {'type': GET, \
         'url': 'http://127.0.0.1/a.db', 'headers': {User-Agent=pintaildb/0.2.1, Range='bytes=0-11'}, 'start_time': \
         '2026-12-25 11:41:34.905939', 'duration_ms': 7, 'duration_us': 7920, 'request_body_length': NULL}, 'response': \
         {'status': TooManyRequests_429, 'reason': Too Many Requests, 'headers': {Retry-After=20, content-length=0}}}\"";

    #[test]
    fn a_request_is_one_short_line() {
        let short = "2026-12-25 11:41:34.905939 GET http://127.0.0.1/a.db bytes=0-11: TooManyRequests_429 in 7 ms, \
                     Retry-After: 20";
        assert_eq!(request(LOGGED).unwrap(), short);
        let none = LOGGED
            .replace("Retry-After=20, ", "")
            .replace(", Range='bytes=0-11'", "");
        assert_eq!(
            request(&none).unwrap(),
            "2026-12-25 11:41:34.905939 GET http://127.0.0.1/a.db: TooManyRequests_429 in 7 ms"
        );
        assert_eq!(request("something else"), None);
    }

    #[test]
    fn the_last_requests_are_shown() {
        assert_eq!(last_requests("a line\n"), "no HTTP request was answered");
        let output = format!("a line\n{}", format!("{LOGGED}\n").repeat(SHOWN + 2));
        let text = last_requests(&output);
        assert!(
            text.starts_with("the last 10 of 12 answered HTTP requests:\n  2026-12-25"),
            "{text}"
        );
        assert_eq!(text.lines().count(), SHOWN + 1);
    }

    #[test]
    fn only_a_download_that_its_server_held_up_is_tried_again() {
        let timed_out = format!("{TIMED_OUT} 60s");
        assert!(is_tried_again(FILES[0], &timed_out));
        assert!(!is_tried_again(FILES[0], "worker crashed (signal: 6)"));
        assert!(!is_tried_again("test/sql/attach/attach.test", &timed_out));
        for refused in [
            "Query unexpectedly failed:\nHTTP Error: HTTP HEAD error on 'https://127.0.0.1/a.db' (HTTP 503 Service \
             Unavailable) The server asked for fewer requests",
            "IO Error: Could not establish connection (Connection refused (os error 61)) error for HTTP HEAD to \
             'https://127.0.0.1/a.csv'",
        ] {
            assert!(is_tried_again(FILES[0], refused), "{refused}");
            assert!(!is_tried_again("test/sql/attach/attach.test", refused), "{refused}");
        }
        let missing = "HTTP Error: HTTP HEAD error on 'https://127.0.0.1/a.db' (HTTP 404 Not Found)";
        assert!(!is_tried_again(FILES[0], missing));
        assert!(is_tried_again(READS_THE_LOG, &timed_out) && !prints_requests(READS_THE_LOG));
    }

    #[test]
    fn the_files_are_in_the_known_passing_list() {
        let known = include_str!("../known_passing.txt");
        for file in FILES {
            assert!(known.lines().any(|line| line == *file), "{file}");
        }
    }
}
