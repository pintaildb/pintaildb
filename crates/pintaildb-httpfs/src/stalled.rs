//! GETs and HEADs that get stuck: a request is sent, and then nothing comes, or no more of it, while other requests to
//! the same server go on. Waiting for `http_timeout` would hold up the query for half a minute.
//!
//! A request nothing came of for [`HttpParams::stalled_after_ms`] is sent again on a new connection, and the first one
//! goes on beside it: a server may just be slow to answer, and must not be asked in vain again and again. The one that
//! something comes of first is waited for, the other is dropped. What arrived already is not asked for again where the
//! second answer is sure to continue the first: both are of the same strong ETag, and the range that is left fits. A
//! request that is slow but steady is left alone. A request is sent again so at most `http_retries` times, which are
//! not taken from the retries of one that fails, and a server gets [`MOST_EXTRA`] such requests at once: where all
//! requests are stuck, the line is what fails, and more of them don't help.

use crate::client::{Head, HttpParams, Method, RequestError, Response, follow_redirects, is_s3_request_timeout};
use crate::retry::{Retries, is_throttled};
use bytes::Bytes;
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::task::Poll;
use std::time::{Duration, SystemTime};
use tokio::time::Instant;

/// The most requests to one server that are on their way beside a stuck one, in the whole process.
const MOST_EXTRA: usize = 8;

/// For how many times [`HttpParams::stalled_after_ms`] a server that asked for fewer requests gets no more of them.
const PAUSE: u32 = 4;

/// The requests beside stuck ones that are on their way, by server.
static EXTRA: Mutex<BTreeMap<String, Server>> = Mutex::new(BTreeMap::new());

#[derive(Default)]
struct Server {
    extra: usize,
    /// until when it gets no more of them, as it asked for fewer requests
    pause: Option<Instant>,
}

/// One of the [`MOST_EXTRA`] requests, until it is dropped.
struct Extra(String);

impl Extra {
    fn take(url: &str) -> Option<Self> {
        let server: String = url.split('/').take(3).collect::<Vec<_>>().join("/");
        let (mut servers, now) = (EXTRA.lock(), Instant::now());
        servers.retain(|_, server| server.extra > 0 || server.pause.is_some_and(|until| until > now));
        let known = servers.entry(server.clone()).or_default();
        if known.extra >= MOST_EXTRA || known.pause.is_some_and(|until| until > now) {
            return None;
        }
        known.extra += 1;
        Some(Self(server))
    }

    /// The server asked for fewer requests.
    fn pause(&self, wait: Duration) {
        if let Some(server) = EXTRA.lock().get_mut(&self.0) {
            server.pause = Some(Instant::now() + wait);
        }
    }
}

impl Drop for Extra {
    fn drop(&mut self) {
        if let Some(server) = EXTRA.lock().get_mut(&self.0) {
            server.extra -= 1;
        }
    }
}

/// What came of a request so far.
#[derive(Debug)]
pub(crate) struct Progress(Mutex<Arrived>);

#[derive(Debug)]
struct Arrived {
    head: Option<Head>,
    chunks: Vec<Bytes>,
    received: u64,
    last: Instant,
}

impl Default for Progress {
    fn default() -> Self {
        Self(Mutex::new(Arrived {
            head: None,
            chunks: Vec::new(),
            received: 0,
            last: Instant::now(),
        }))
    }
}

impl Progress {
    /// The status and headers of an answer came: the first, or that of the URL the one before redirected to.
    pub fn head(&self, head: &Head) {
        let mut arrived = self.0.lock();
        arrived.head = Some(head.clone());
        arrived.chunks.clear();
        arrived.last = Instant::now();
    }

    /// A part of the body came.
    pub fn chunk(&self, chunk: Bytes) {
        let mut arrived = self.0.lock();
        arrived.received += chunk.len() as u64;
        arrived.chunks.push(chunk);
        arrived.last = Instant::now();
    }

    /// The body, all of it having come.
    pub fn take_body(&self) -> Bytes {
        concat(std::mem::take(&mut self.0.lock().chunks))
    }
}

fn concat(mut chunks: Vec<Bytes>) -> Bytes {
    if chunks.len() == 1 {
        return chunks.remove(0);
    }
    let mut body = Vec::with_capacity(chunks.iter().map(Bytes::len).sum());
    for chunk in &chunks {
        body.extend_from_slice(chunk);
    }
    body.into()
}

/// The first part of an answer, which another request asks the rest of.
#[derive(Debug, Clone)]
struct Begun {
    head: Head,
    chunks: Vec<Bytes>,
    rest: Rest,
}

/// The bytes that are left of an answer: from `start` to `end` (the last) of a file of `total` bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rest {
    start: u64,
    end: u64,
    total: u64,
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim())
}

/// `Content-Range: bytes start-end/total`.
fn content_range(headers: &[(String, String)]) -> Option<Rest> {
    let (range, total) = header(headers, "content-range")?
        .strip_prefix("bytes ")?
        .split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let (start, end, total) = (start.parse().ok()?, end.parse().ok()?, total.parse().ok()?);
    (start <= end && end < total).then_some(Rest { start, end, total })
}

/// The ETag of an answer whose bytes can be joined with those of another that has it too: a strong one.
fn strong_etag(headers: &[(String, String)]) -> Option<&str> {
    header(headers, "etag").filter(|etag| etag.starts_with('"'))
}

/// What is left of an answer of which `received` bytes came; none where a second answer cannot be known to continue it.
fn rest(head: &Head, received: u64) -> Option<Rest> {
    if received == 0 || header(&head.headers, "content-encoding").is_some() {
        return None;
    }
    strong_etag(&head.headers)?;
    let whole = match head.status {
        206 => content_range(&head.headers)?,
        200 => {
            let total: u64 = header(&head.headers, "content-length")?.parse().ok()?;
            Rest {
                start: 0,
                end: total.checked_sub(1)?,
                total,
            }
        }
        _ => return None,
    };
    let start = whole.start + received;
    (start <= whole.end).then_some(Rest { start, ..whole })
}

/// Whether a request to `url` with these headers may ask for another range: not where the range is part of what is
/// signed (Azure's shared key, or a signature in the headers or the URL that names it).
fn may_change_range(url: &str, headers: &[(String, String)]) -> bool {
    if header(headers, "x-ms-range").is_some() {
        return false;
    }
    let authorization = header(headers, "authorization").unwrap_or_default();
    let in_header = authorization
        .split_once("SignedHeaders=")
        .map_or("", |(_, rest)| rest.split(',').next().unwrap_or_default());
    // `X-Amz-SignedHeaders` of a presigned URL, `X-Goog-SignedHeaders` of Google's
    let in_url = url.split_once('?').map_or("", |(_, query)| query).split('&');
    let in_url = in_url
        .filter_map(|parameter| parameter.split_once('='))
        .find(|(name, _)| name.to_ascii_lowercase().ends_with("-signedheaders"))
        .map_or("", |(_, names)| names);
    let names_range = |names: &str| {
        let names = names.to_ascii_lowercase().replace("%3b", ";");
        names.split(';').any(|name| name.trim() == "range")
    };
    !authorization.starts_with("SharedKey") && !names_range(in_header) && !names_range(in_url)
}

/// What the answer to a request sent again is to the one before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fits {
    /// it answers the whole request, also by refusing it (expired credentials, a file that changed)
    Whole,
    /// it is what was left
    Continues,
    /// it is neither: an error that may pass, or of another version of the file
    No,
}

/// Whether an answer with `status` refuses the request itself, so that the one before it has nothing better to give. An
/// error that may pass (429, 5xx) says nothing of that one.
fn refuses(status: u16) -> bool {
    matches!(status, 400 | 401 | 403 | 404 | 410 | 412)
}

impl Begun {
    fn fits(&self, head: &Head) -> Fits {
        match head.status {
            200 => Fits::Whole,
            status if refuses(status) => Fits::Whole,
            206 if content_range(&head.headers) == Some(self.rest)
                && strong_etag(&head.headers) == strong_etag(&self.head.headers)
                && header(&head.headers, "content-encoding").is_none() =>
            {
                Fits::Continues
            }
            _ => Fits::No,
        }
    }
}

type Answer<'a> = Pin<Box<dyn Future<Output = Result<Response, RequestError>> + Send + 'a>>;

/// A request on its way.
struct Flight<'a> {
    answer: Answer<'a>,
    progress: std::sync::Arc<Progress>,
    headers: Vec<(String, String)>,
    /// what came before this request, which asks for the rest
    begun: Option<Begun>,
    start: SystemTime,
    tick: Instant,
}

/// A request that ended, or that is given up, for the log and the counters.
pub(crate) struct Ended<'a> {
    pub headers: &'a [(String, String)],
    pub start: SystemTime,
    pub duration: Duration,
    pub received: u64,
    pub outcome: Result<&'a Response, &'a RequestError>,
}

/// Where a request goes, and what is told of each time it is sent.
pub(crate) struct Watched<'a> {
    pub method: Method,
    pub url: &'a str,
    pub headers: &'a [(String, String)],
    pub params: &'a HttpParams,
    pub ended: &'a (dyn Fn(Ended<'_>) + Send + Sync),
}

impl<'a> Watched<'a> {
    fn start(&self, headers: Vec<(String, String)>, begun: Option<Begun>, new_connection: bool) -> Flight<'a> {
        let progress = std::sync::Arc::new(Progress::default());
        let (method, url, params) = (self.method, self.url, self.params);
        let answer = {
            let (headers, progress) = (headers.clone(), std::sync::Arc::clone(&progress));
            async move { follow_redirects(method, url, &headers, &Bytes::new(), params, new_connection, &progress).await }
        };
        Flight {
            answer: Box::pin(answer),
            progress,
            headers,
            begun,
            start: SystemTime::now(),
            tick: Instant::now(),
        }
    }

    /// The request once more, on a connection of its own: for what is left of `stuck`, where that can be asked for.
    fn again(&self, stuck: &Flight<'_>) -> Flight<'a> {
        let mut headers = self.headers.to_vec();
        let begun = stuck.arrived().filter(|_| may_change_range(self.url, self.headers));
        if let Some(Begun { rest, .. }) = &begun {
            headers.retain(|(name, _)| !name.eq_ignore_ascii_case("range"));
            headers.push(("Range".to_string(), format!("bytes={}-{}", rest.start, rest.end)));
        }
        self.start(headers, begun, true)
    }

    fn report(&self, flight: &Flight<'_>, outcome: Result<&Response, &RequestError>) {
        (self.ended)(Ended {
            headers: &flight.headers,
            start: flight.start,
            duration: flight.tick.elapsed(),
            received: flight.progress.0.lock().received,
            outcome,
        });
    }

    /// `flight` ended with `result`: the answer to the request, with what came before it.
    fn finish(&self, flight: Flight<'_>, result: Result<Response, RequestError>) -> Result<Response, RequestError> {
        self.report(&flight, result.as_ref());
        let response = result?;
        let Some(begun) = flight.begun else {
            return Ok(response);
        };
        let head = Head::of(&response);
        match begun.fits(&head) {
            Fits::Whole => Ok(response),
            Fits::Continues => {
                let mut chunks = begun.chunks;
                chunks.push(response.body);
                Ok(begun.head.with_body(concat(chunks)))
            }
            Fits::No => Err(RequestError(
                "Failed to read connection (the rest of the answer could not be read)".into(),
            )),
        }
    }

    /// The answer to the request, which is sent again when it is stuck, as often as `retries` allows.
    pub async fn send(&self, retries: &mut Retries) -> Result<Response, RequestError> {
        let limit = Duration::from_millis(self.params.stalled_after_ms);
        let mut flight = self.start(self.headers.to_vec(), None, false);
        let mut not_before = Instant::now() + limit;
        loop {
            // the timer is polled last: what has arrived is seen before it says that nothing did
            let mut timer = Box::pin(tokio::time::sleep_until(not_before));
            let ended = poll_fn(|cx| {
                if let Poll::Ready(result) = flight.answer.as_mut().poll(cx) {
                    return Poll::Ready(Some(result));
                }
                let due = (flight.progress.0.lock().last + limit).max(not_before);
                if timer.deadline() != due {
                    timer.as_mut().reset(due);
                }
                timer.as_mut().poll(cx).map(|()| None)
            })
            .await;
            if let Some(result) = ended {
                return self.finish(flight, result);
            }
            let Some(extra) = Extra::take(self.url) else {
                // its turn comes when one of the others ends
                not_before = Instant::now() + limit / 20;
                continue;
            };
            if !retries.again_when_stalled(self.params) {
                drop(extra);
                let result = flight.answer.as_mut().await;
                return self.finish(flight, result);
            }
            let again = self.again(&flight);
            match self.race(flight, again, &extra).await {
                Raced::Ended(result) => return result,
                Raced::Goes(winner) => flight = winner,
            }
            drop(extra);
            not_before = Instant::now() + limit;
        }
    }

    /// The first of two requests that something comes of: `stuck`, or `again`, which was sent after it.
    async fn race(&self, mut stuck: Flight<'a>, mut again: Flight<'a>, extra: &Extra) -> Raced<'a> {
        enum First {
            Stuck(Option<Result<Response, RequestError>>),
            Again(Option<Result<Response, RequestError>>),
        }
        let before = stuck.progress.0.lock().last;
        let first = poll_fn(|cx| {
            if let Poll::Ready(result) = stuck.answer.as_mut().poll(cx) {
                return Poll::Ready(First::Stuck(Some(result)));
            }
            if stuck.progress.0.lock().last != before {
                return Poll::Ready(First::Stuck(None));
            }
            if let Poll::Ready(result) = again.answer.as_mut().poll(cx) {
                return Poll::Ready(First::Again(Some(result)));
            }
            if again.goes() {
                return Poll::Ready(First::Again(None));
            }
            Poll::Pending
        })
        .await;
        let (stalled, not_needed) = (
            RequestError(format!(
                "Nothing came for {} ms, the request was sent again",
                self.params.stalled_after_ms
            )),
            RequestError("Not needed, the request before went on".into()),
        );
        match first {
            First::Stuck(Some(Ok(response))) => {
                self.report(&again, Err(&not_needed));
                Raced::Ended(self.finish(stuck, Ok(response)))
            }
            // it failed, but the other is on its way
            First::Stuck(Some(Err(error))) => {
                self.report(&stuck, Err(&error));
                Raced::Goes(again)
            }
            First::Stuck(None) => {
                self.report(&again, Err(&not_needed));
                Raced::Goes(stuck)
            }
            First::Again(None) => {
                self.report(&stuck, Err(&stalled));
                Raced::Goes(again)
            }
            First::Again(Some(Ok(response)))
                if again.accepts(&Head::of(&response))
                    && !is_throttled(&response)
                    && !is_s3_request_timeout(&response) =>
            {
                self.report(&stuck, Err(&stalled));
                Raced::Ended(self.finish(again, Ok(response)))
            }
            // nothing to use: the first is still the best there is
            First::Again(Some(result)) => {
                if result.as_ref().is_ok_and(is_throttled) {
                    extra.pause(Duration::from_millis(self.params.stalled_after_ms) * PAUSE);
                }
                self.report(&again, result.as_ref());
                Raced::Goes(stuck)
            }
        }
    }
}

enum Raced<'a> {
    Ended(Result<Response, RequestError>),
    Goes(Flight<'a>),
}

impl Flight<'_> {
    /// What came so far, that of the requests before it included, if the rest can be asked for.
    fn arrived(&self) -> Option<Begun> {
        let arrived = self.progress.0.lock();
        let (Some(head), true) = (&arrived.head, !arrived.chunks.is_empty()) else {
            return self.begun.clone();
        };
        let received: usize = arrived.chunks.iter().map(Bytes::len).sum();
        let rest = rest(head, received as u64);
        match &self.begun {
            Some(begun) if begun.fits(head) == Fits::Continues => {
                let mut chunks = begun.chunks.clone();
                chunks.extend(arrived.chunks.iter().cloned());
                Some(Begun {
                    head: begun.head.clone(),
                    chunks,
                    rest: rest?,
                })
            }
            _ => Some(Begun {
                head: head.clone(),
                chunks: arrived.chunks.clone(),
                rest: rest?,
            }),
        }
    }

    /// Whether an answer with `head` is one to the request that was sent again.
    fn accepts(&self, head: &Head) -> bool {
        match &self.begun {
            Some(begun) => begun.fits(head) != Fits::No,
            None => (200..400).contains(&head.status) || refuses(head.status),
        }
    }

    /// Whether a part of an answer came that can be used. An error is judged when all of it is there.
    fn goes(&self) -> bool {
        let arrived = self.progress.0.lock();
        !arrived.chunks.is_empty()
            && (arrived.head.as_ref()).is_some_and(|head| head.status < 300 && self.accepts(head))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{Counters, request, request_with_body};
    use crate::test_server::TestServer;
    use pintaildb_common::file_system::HttpCounters;
    use std::sync::Arc;
    use std::sync::atomic::Ordering::SeqCst;

    const STALLED_AFTER: u64 = 300;

    fn params() -> HttpParams {
        HttpParams {
            stalled_after_ms: STALLED_AFTER,
            retry_wait_ms: 1,
            ..HttpParams::default()
        }
    }

    fn data(seed: u32) -> Vec<u8> {
        (0..40_000u32).map(|i| (i * 7 + i / 251 + seed) as u8).collect()
    }

    fn server() -> TestServer {
        let server = TestServer::start();
        server.put("f", data(0));
        server
    }

    fn range(range: &str) -> Vec<(String, String)> {
        vec![("Range".to_string(), format!("bytes={range}"))]
    }

    /// The ranges asked for so far, "" for a request without one.
    fn asked(server: &TestServer) -> Vec<String> {
        let requests = server.behaviour.requests.lock().unwrap();
        requests
            .iter()
            .map(|(_, headers)| header(headers, "range").unwrap_or_default().to_string())
            .collect()
    }

    fn hang(server: &TestServer, after: Option<usize>, times: usize) {
        *server.behaviour.hang_next.lock().unwrap() = Some((after, times));
    }

    #[test]
    fn a_request_that_gets_no_answer_is_sent_again() {
        let server = server();
        let counters = Arc::new(HttpCounters::default());
        let params = HttpParams {
            counters: Counters(Some(Arc::clone(&counters))),
            ..params()
        };
        let start = std::time::Instant::now();
        hang(&server, None, 1);
        let response = request(Method::Get, &server.url("f"), &range("100-199"), &params).unwrap();
        assert_eq!((response.status, &response.body[..]), (206, &data(0)[100..200]));
        assert_eq!(asked(&server), ["bytes=100-199", "bytes=100-199"]);
        assert_eq!(
            (counters.get.load(SeqCst), counters.bytes_received.load(SeqCst)),
            (2, 100)
        );
        hang(&server, None, 1);
        let response = request(Method::Head, &server.url("f"), &[], &params).unwrap();
        assert_eq!(response.header("content-length"), Some("40000"));
        assert_eq!(server.behaviour.heads.load(SeqCst), 2);
        assert!(start.elapsed() < Duration::from_secs(20), "waited for http_timeout");
    }

    #[test]
    fn only_what_did_not_arrive_is_asked_for_again() {
        let server = server();
        // twice stuck after 1000 bytes
        hang(&server, Some(1000), 2);
        let response = request(Method::Get, &server.url("f"), &range("5000-19999"), &params()).unwrap();
        assert_eq!((response.status, &response.body[..]), (206, &data(0)[5000..20_000]));
        assert_eq!(response.header("content-range"), Some("bytes 5000-19999/40000"));
        assert_eq!(
            asked(&server),
            ["bytes=5000-19999", "bytes=6000-19999", "bytes=7000-19999"]
        );
        // a request for the whole file
        hang(&server, Some(1000), 1);
        let response = request(Method::Get, &server.url("f"), &[], &params()).unwrap();
        assert_eq!((response.status, &response.body[..]), (200, &data(0)[..]));
        assert_eq!(asked(&server)[3..], ["", "bytes=1000-39999"]);
    }

    #[test]
    fn all_is_asked_for_again_where_the_rest_may_not_fit() {
        let server = server();
        // a signature that names the range
        let mut signed = range("5000-19999");
        for authorization in [
            "SharedKey a:b",
            "AWS4-HMAC-SHA256 Credential=c, SignedHeaders=host;range, Signature=s",
        ] {
            signed.push(("Authorization".to_string(), authorization.to_string()));
            hang(&server, Some(1000), 1);
            let response = request(Method::Get, &server.url("f"), &signed, &params()).unwrap();
            assert_eq!(response.body[..], data(0)[5000..20_000]);
            signed.pop();
        }
        // one in the URL
        for query in [
            "X-Amz-SignedHeaders=host%3Brange&X-Amz-Signature=s",
            "a=b&X-Goog-SignedHeaders=host;range",
        ] {
            hang(&server, Some(1000), 1);
            let response = request(Method::Get, &server.url(&format!("f?{query}")), &signed, &params()).unwrap();
            assert_eq!(response.body[..], data(0)[5000..20_000]);
        }
        // no ETag
        server.behaviour.no_validators.store(true, SeqCst);
        hang(&server, Some(1000), 1);
        let response = request(Method::Get, &server.url("f"), &signed, &params()).unwrap();
        assert_eq!(response.body[..], data(0)[5000..20_000]);
        assert_eq!(asked(&server), ["bytes=5000-19999"; 10]);
        server.behaviour.no_validators.store(false, SeqCst);
        // a server that takes no notice of ranges sends all, which is taken
        server.behaviour.ignore_ranges.store(true, SeqCst);
        hang(&server, Some(1000), 1);
        let response = request(Method::Get, &server.url("f"), &[], &params()).unwrap();
        assert_eq!((response.status, &response.body[..]), (200, &data(0)[..]));
    }

    #[test]
    fn two_versions_of_a_file_are_not_joined() {
        let server = server();
        hang(&server, Some(1000), 1);
        let change = std::thread::spawn({
            let server = server.clone();
            move || {
                while server.behaviour.gets.load(SeqCst) == 0 {
                    std::thread::sleep(Duration::from_millis(5));
                }
                let mut etags = server.behaviour.etags.lock().unwrap();
                server.put("f", data(99));
                etags.insert("/f".to_string(), "\"v2\"".to_string());
            }
        });
        let params = HttpParams { timeout: 2, ..params() };
        let response = request(Method::Get, &server.url("f"), &range("5000-19999"), &params).unwrap();
        change.join().unwrap();
        assert_eq!(response.header("etag"), Some("\"v2\""));
        assert_eq!(response.body[..], data(99)[5000..20_000]);
    }

    #[test]
    fn what_is_merely_slow_is_waited_for() {
        let server = server();
        // steady, for four times as long as a request may be silent
        *server.behaviour.trickle.lock().unwrap() = Some((1000, 30));
        let response = request(Method::Get, &server.url("f"), &[], &params()).unwrap();
        assert_eq!(response.body[..], data(0)[..]);
        assert_eq!(asked(&server).len(), 1);
        // a server that takes long to answer each request is asked once more, not again and again, and the first
        // answer is taken
        *server.behaviour.trickle.lock().unwrap() = None;
        server.behaviour.get_delay_ms.store(4 * STALLED_AFTER as usize, SeqCst);
        let start = std::time::Instant::now();
        let response = request(Method::Get, &server.url("f"), &[], &params()).unwrap();
        assert_eq!(response.body[..], data(0)[..]);
        assert!(
            start.elapsed() < Duration::from_millis(5 * STALLED_AFTER),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(asked(&server).len(), 3);
    }

    /// The first request is slow to be answered, and each repeat gets `answer` at once (none: the connection is
    /// closed). The first one's answer is the result; how many repeats there were.
    fn repeats_that_get(answer: Option<&'static str>) -> usize {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/f", listener.local_addr().unwrap());
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        std::thread::spawn({
            let asked = Arc::clone(&asked);
            move || {
                for stream in listener.incoming() {
                    let (mut stream, first) = (stream.unwrap(), asked.fetch_add(1, SeqCst) == 0);
                    std::thread::spawn(move || {
                        use std::io::{BufRead, BufReader, Write};
                        let mut line = String::new();
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        while reader.read_line(&mut line).unwrap() > 2 {}
                        let answer = if first {
                            std::thread::sleep(Duration::from_millis(3 * STALLED_AFTER + STALLED_AFTER / 2));
                            Some("200 OK\r\nContent-Length: 5\r\n\r\nfirst")
                        } else {
                            answer
                        };
                        if let Some(answer) = answer {
                            let _ = stream.write_all(format!("HTTP/1.1 {answer}").as_bytes());
                        }
                    });
                }
            }
        });
        let response = request(Method::Get, &url, &[], &params()).unwrap();
        assert_eq!(
            (response.status, &response.body[..]),
            (200, &b"first"[..]),
            "{answer:?}"
        );
        assert_eq!(response.throttled_retries, 0);
        asked.load(SeqCst) - 1
    }

    #[test]
    fn an_error_that_may_pass_leaves_the_first_request_alone() {
        // a server that asks for fewer requests gets no more of them for now
        for throttled in [
            "429 Too Many Requests\r\nContent-Length: 0\r\n\r\n",
            "503 Slow Down\r\nContent-Length: 4\r\n\r\nslow",
            "400 Bad Request\r\nContent-Length: 36\r\n\r\n<Error><Code>SlowDown</Code></Error>",
        ] {
            assert_eq!(repeats_that_get(Some(throttled)), 1, "{throttled}");
        }
        for passing in [
            Some("500 Internal Server Error\r\nContent-Length: 5\r\n\r\nerror"),
            Some("502 Bad Gateway\r\nContent-Length: 0\r\n\r\n"),
            Some("416 Range Not Satisfiable\r\nContent-Length: 0\r\n\r\n"),
            None,
        ] {
            let repeats = repeats_that_get(passing);
            assert!((1..=3).contains(&repeats), "{repeats}: {passing:?}");
        }
    }

    #[test]
    fn a_refusal_of_the_repeat_is_the_answer() {
        // credentials that expired meanwhile: who signs the requests has to know, and signs it anew
        let server = server();
        hang(&server, Some(1000), 1);
        let refuse = std::thread::spawn({
            let server = server.clone();
            move || {
                while server.behaviour.hanging.load(SeqCst) == 0 {
                    std::thread::sleep(Duration::from_millis(5));
                }
                *server.behaviour.credentials.lock().unwrap() = Some(crate::test_server::S3Credentials::default());
            }
        });
        let response = request(Method::Get, &server.url("f"), &range("0-9999"), &params()).unwrap();
        refuse.join().unwrap();
        assert_eq!(response.status, 403);
        assert_eq!(asked(&server), ["bytes=0-9999", "bytes=1000-9999"]);
    }

    #[test]
    fn an_answer_of_unknown_length_is_asked_for_whole() {
        let server = server();
        server.behaviour.chunked.store(true, SeqCst);
        // the file changes while the first answer is stuck: nothing of that is in the result
        hang(&server, Some(5000), 1);
        let change = std::thread::spawn({
            let server = server.clone();
            move || {
                while server.behaviour.hanging.load(SeqCst) == 0 {
                    std::thread::sleep(Duration::from_millis(5));
                }
                server.put("f", data(99));
            }
        });
        let response = request(Method::Get, &server.url("f"), &[], &params()).unwrap();
        change.join().unwrap();
        assert_eq!(response.header("content-length"), None);
        assert_eq!(response.body[..], data(99)[..]);
        assert_eq!(asked(&server), ["", ""]);
    }

    /// The answers to `count` requests at once.
    fn at_once(server: &TestServer, params: &HttpParams, count: usize) -> Vec<Result<Response, RequestError>> {
        std::thread::scope(|scope| {
            let threads: Vec<_> = (0..count)
                .map(|_| scope.spawn(|| request(Method::Get, &server.url("f"), &range("0-99"), params)))
                .collect();
            threads.into_iter().map(|thread| thread.join().unwrap()).collect()
        })
    }

    #[test]
    fn a_dead_line_gets_few_requests_more() {
        const COUNT: usize = 30;
        let server = server();
        let params = HttpParams { timeout: 3, ..params() };
        hang(&server, None, usize::MAX);
        let answers = std::thread::scope(|scope| {
            let answers = scope.spawn(|| at_once(&server, &params, COUNT));
            // all are long stuck, and not yet given up
            std::thread::sleep(Duration::from_millis(2000));
            assert_eq!(server.behaviour.hanging.load(SeqCst), COUNT + MOST_EXTRA);
            assert_eq!(asked(&server).len(), COUNT + MOST_EXTRA);
            // the line is back
            *server.behaviour.hang_next.lock().unwrap() = None;
            answers.join().unwrap()
        });
        assert!(
            answers
                .iter()
                .all(|answer| answer.as_ref().unwrap().body[..] == data(0)[..100])
        );
        // where only the requests are stuck and not the line, all take their turn
        let start = std::time::Instant::now();
        let before = asked(&server).len();
        hang(&server, None, COUNT);
        let answers = at_once(&server, &params, COUNT);
        assert!(
            answers
                .iter()
                .all(|answer| answer.as_ref().unwrap().body[..] == data(0)[..100])
        );
        assert_eq!(asked(&server).len() - before, 2 * COUNT);
        assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
        let servers = EXTRA.lock();
        assert!(
            servers
                .get(server.url("").trim_end_matches('/'))
                .is_none_or(|known| known.extra == 0)
        );
    }

    #[test]
    fn a_stopped_query_ends_both_requests() {
        use pintaildb_common::interrupt::{InterruptHandle, InterruptState, with_state};
        let server = server();
        hang(&server, None, usize::MAX);
        let handle = InterruptHandle::new();
        let waiting = |count: usize| {
            let start = std::time::Instant::now();
            while server.behaviour.hanging.load(SeqCst) != count {
                assert!(start.elapsed() < Duration::from_secs(5), "{count} requests");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        std::thread::scope(|scope| {
            let query = scope.spawn(|| {
                let state = InterruptState {
                    deadline: None,
                    handle: Some(handle.clone()),
                };
                with_state(state, || request(Method::Get, &server.url("f"), &[], &params()))
            });
            waiting(2);
            handle.interrupt();
            assert_eq!(query.join().unwrap().unwrap_err().0, "Interrupted!");
        });
        waiting(0);
        assert_eq!(asked(&server).len(), 2);
    }

    #[test]
    fn repeats_have_a_limit() {
        let server = server();
        hang(&server, None, 1);
        let none = HttpParams {
            retries: 0,
            timeout: 1,
            ..params()
        };
        let error = request(Method::Get, &server.url("f"), &[], &none).unwrap_err();
        assert_eq!((error.0.as_str(), asked(&server).len()), ("Timeout", 1));
        // each time stuck a little later: three more, and then what http_timeout says
        let server = self::server();
        hang(&server, Some(10), usize::MAX);
        let some = HttpParams {
            retries: 3,
            timeout: 1,
            ..params()
        };
        assert!(request(Method::Get, &server.url("f"), &[], &some).is_err());
        assert_eq!(asked(&server).len(), 1 + 3 + 3);
    }

    #[test]
    fn writes_are_not_sent_again_beside_the_first() {
        for (method, sent) in [(Method::Post, 1), (Method::Put, 2)] {
            let server = server();
            hang(&server, None, usize::MAX);
            let params = HttpParams {
                retries: 1,
                timeout: 1,
                ..params()
            };
            let error = request_with_body(method, &server.url("g"), &[], Bytes::from_static(b"x"), &params);
            assert_eq!(error.unwrap_err().0, "Timeout");
            // a PUT once more after http_timeout, as ever
            assert_eq!(asked(&server).len(), sent, "{method:?}");
        }
    }

    #[test]
    fn a_signed_range_is_not_changed() {
        for (url, may) in [
            ("http://h/f", true),
            ("http://h/f?X-Amz-SignedHeaders=host&X-Amz-Signature=range", true),
            ("http://h/range;range?range=1", true),
            ("http://h/f?X-Amz-SignedHeaders=host;range", false),
            ("http://h/f?x-amz-signedheaders=host%3brange%3bx-amz-date&a=b", false),
            ("http://h/f?a=b&X-Goog-SignedHeaders=range", false),
        ] {
            assert_eq!(may_change_range(url, &range("0-9")), may, "{url}");
        }
    }

    #[test]
    fn the_rest_of_an_answer() {
        let head = |status, headers: &[(&str, &str)]| Head {
            status,
            reason: String::new(),
            headers: headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
            url: String::new(),
        };
        let etag = ("etag", "\"a\"");
        let ranged = head(206, &[etag, ("content-range", "bytes 10-19/100")]);
        let left = |start, end, total| Some(Rest { start, end, total });
        assert_eq!(rest(&ranged, 4), left(14, 19, 100));
        assert_eq!(rest(&ranged, 0), None);
        assert_eq!(rest(&ranged, 10), None);
        assert_eq!(rest(&head(200, &[etag, ("content-length", "50")]), 4), left(4, 49, 50));
        for no in [
            head(200, &[etag]),
            head(200, &[("etag", "W/\"a\""), ("content-length", "50")]),
            head(200, &[("content-length", "50")]),
            head(200, &[etag, ("content-length", "50"), ("content-encoding", "gzip")]),
            head(206, &[etag, ("content-range", "bytes 10-19/*")]),
            head(404, &[etag, ("content-length", "50")]),
        ] {
            assert_eq!(rest(&no, 4), None, "{no:?}");
        }
        let begun = Begun {
            rest: rest(&ranged, 4).unwrap(),
            head: ranged,
            chunks: Vec::new(),
        };
        for (answer, fits) in [
            (
                head(206, &[etag, ("content-range", "bytes 14-19/100")]),
                Fits::Continues,
            ),
            (head(206, &[etag, ("content-range", "bytes 14-18/100")]), Fits::No),
            (head(206, &[etag, ("content-range", "bytes 14-19/101")]), Fits::No),
            (
                head(206, &[("etag", "\"b\""), ("content-range", "bytes 14-19/100")]),
                Fits::No,
            ),
            (head(206, &[("content-range", "bytes 14-19/100")]), Fits::No),
            (head(200, &[]), Fits::Whole),
            (head(412, &[]), Fits::Whole),
            (head(416, &[]), Fits::No),
            (head(503, &[]), Fits::No),
        ] {
            assert_eq!(begun.fits(&answer), fits, "{answer:?}");
        }
    }
}
