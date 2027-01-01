//! GETs and HEADs that get stuck: a request is sent, and then nothing comes, or no more of it, or next to nothing (a
//! connection that lost packets may get 16 KB every few seconds, for minutes), while other requests to the same server
//! go on. Waiting for `http_timeout` would hold up the query for half a minute.
//!
//! A request nothing came of for [`HttpParams::stalled_after_ms`], or less than a [`STARVED`]th of what other reads
//! from the server get in that time, is sent again on a new connection. The first one goes on beside it, as it may just
//! be slow to answer or to start, until one of the two is done or clearly ahead; the other is dropped then. What arrived
//! already is not asked for again where the second answer is sure to continue the first: both are of the same strong
//! ETag, and the range that is left fits.
//!
//! A read that is slow is left alone where the others are as slow: it is the line then, or the server, and more requests
//! don't help. A request is sent again at most `http_retries` times, which are not taken from the retries of one that
//! fails, and a server gets [`MOST_EXTRA`] such requests at once.

use crate::client::{Head, HttpParams, Method, RequestError, Response, follow_redirects, is_s3_request_timeout};
use crate::retry::{Retries, is_throttled};
use bytes::Bytes;
use parking_lot::Mutex;
use std::collections::{BTreeMap, VecDeque};
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::task::Poll;
use std::time::{Duration, SystemTime};
use tokio::time::Instant;

/// The most requests to one server that are on their way beside a stuck one, in the whole process.
const MOST_EXTRA: usize = 8;

/// For how many times [`HttpParams::stalled_after_ms`] a server that asked for fewer requests gets no more of them.
const PAUSE: u32 = 4;

/// A read gets next to nothing when it gets less than this part of what others get.
const STARVED: f64 = 10.0;

/// The fewest other reads that say what a read should get.
const COMPARED: usize = 4;

/// The fewest bytes of a read whose pace says something: a small one takes the time of its answer, not of its bytes.
const MIN_COMPARED_BYTES: u64 = 64 << 10;

/// The most finished reads a server is remembered by, and for how many times [`HttpParams::stalled_after_ms`].
const FINISHED: usize = 32;
const REMEMBERED: u32 = 6;

/// How many bytes one of two requests has to be ahead of the other for that one to be dropped: more than a connection
/// gets before it can turn out to be stuck as well.
const AHEAD: u64 = 256 << 10;

/// How many times as much as the other one of two requests has to get for that one to be dropped before it is [`AHEAD`].
/// Which of two that crawl alike is a few bytes ahead is chance, and either may be the one that recovers.
const FASTER: u64 = 2;

/// What is known of the servers requests go to.
#[cfg(not(test))]
static SERVERS: Mutex<BTreeMap<String, Server>> = Mutex::new(BTreeMap::new());
/// A test with a clock of its own has a map of its own, as it can't share times with the others.
#[cfg(test)]
static SERVERS: tests::Servers = tests::Servers(Mutex::new(BTreeMap::new()));

#[derive(Default)]
struct Server {
    /// the requests beside stuck ones that are on their way
    extra: usize,
    /// until when it gets no more of them, as it asked for fewer requests
    pause: Option<Instant>,
    /// the GETs that are on their way
    running: Vec<Weak<Progress>>,
    /// when the last reads were done, and the bytes a second they got
    finished: VecDeque<(Instant, f64)>,
}

/// `https://host:port` of a URL.
fn server_of(url: &str) -> String {
    url.split('/').take(3).collect::<Vec<_>>().join("/")
}

impl Server {
    /// The server of `url`. Others that nothing is left to know of are forgotten.
    fn with<R>(url: &str, limit: Duration, then: impl FnOnce(&mut Self, Instant) -> R) -> R {
        let (mut servers, now) = (SERVERS.lock(), Instant::now());
        let name = server_of(url);
        servers.retain(|key, server| {
            server
                .finished
                .retain(|(at, _)| now.duration_since(*at) < limit * REMEMBERED);
            *key == name
                || server.extra > 0
                || server.pause.is_some_and(|until| until > now)
                || !server.finished.is_empty()
                || server.running.iter().any(|progress| progress.strong_count() > 0)
        });
        then(servers.entry(name).or_default(), now)
    }

    /// The bytes a second that a read other than `than` gets from the server; none where too few are known. The least
    /// of what those get that are running, and what those got that are done: when all are slow now, none is stuck.
    fn pace(&self, than: &Progress, limit: Duration, now: Instant) -> Option<f64> {
        let running: Vec<f64> = (self.running.iter().filter_map(Weak::upgrade))
            .filter(|progress| Arc::as_ptr(progress) != std::ptr::from_ref(than))
            .filter_map(|progress| progress.pace(now, limit))
            .collect();
        let running = (running.len() >= COMPARED).then(|| running.iter().sum::<f64>() / running.len() as f64);
        let mut finished: Vec<f64> = self.finished.iter().map(|(_, pace)| *pace).collect();
        finished.sort_by(f64::total_cmp);
        let finished = (finished.len() >= COMPARED).then(|| finished[finished.len() / 2]);
        match (running, finished) {
            (Some(running), Some(finished)) => Some(running.min(finished)),
            (one, other) => one.or(other),
        }
    }
}

/// One of the [`MOST_EXTRA`] requests, until it is dropped.
struct Extra(String);

impl Extra {
    fn take(url: &str, limit: Duration) -> Option<Self> {
        Server::with(url, limit, |server, now| {
            if server.extra >= MOST_EXTRA || server.pause.is_some_and(|until| until > now) {
                return None;
            }
            server.extra += 1;
            Some(Self(server_of(url)))
        })
    }

    /// The server asked for fewer requests.
    fn pause(&self, wait: Duration) {
        if let Some(server) = SERVERS.lock().get_mut(&self.0) {
            server.pause = Some(Instant::now() + wait);
        }
    }
}

impl Drop for Extra {
    fn drop(&mut self) {
        if let Some(server) = SERVERS.lock().get_mut(&self.0) {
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
    /// the bytes of the answer's body, and those of all answers, redirects included
    body: u64,
    received: u64,
    start: Instant,
    last: Instant,
    /// how much had been received when, for [`Self::since`]
    history: VecDeque<(Instant, u64)>,
}

impl Default for Progress {
    fn default() -> Self {
        let now = Instant::now();
        Self(Mutex::new(Arrived {
            head: None,
            chunks: Vec::new(),
            body: 0,
            received: 0,
            start: now,
            last: now,
            history: VecDeque::new(),
        }))
    }
}

/// How far apart the entries of a [`Arrived::history`] are at least, and how many it has at most: 12 seconds of them.
/// [`HttpParams::stalled_after_ms`] has to stay below that, or a read seems to get more than it does.
const HISTORY_STEP: Duration = Duration::from_millis(20);
const HISTORY: usize = 600;

impl Arrived {
    /// The bytes that came since `at`.
    fn since(&self, at: Instant) -> u64 {
        let before = self.history.partition_point(|(then, _)| *then <= at);
        self.received - before.checked_sub(1).map_or(0, |index| self.history[index].1)
    }
}

impl Progress {
    /// The status and headers of an answer came: the first, or that of the URL the one before redirected to.
    pub fn head(&self, head: &Head) {
        let mut arrived = self.0.lock();
        arrived.head = Some(head.clone());
        arrived.chunks.clear();
        arrived.body = 0;
        arrived.last = Instant::now();
    }

    /// A part of the body came.
    pub fn chunk(&self, chunk: Bytes) {
        let mut arrived = self.0.lock();
        arrived.body += chunk.len() as u64;
        arrived.received += chunk.len() as u64;
        arrived.chunks.push(chunk);
        let (now, received) = (Instant::now(), arrived.received);
        arrived.last = now;
        match arrived.history.back_mut() {
            Some((at, bytes)) if now.duration_since(*at) < HISTORY_STEP => *bytes = received,
            _ => arrived.history.push_back((now, received)),
        }
        if arrived.history.len() > HISTORY {
            arrived.history.pop_front();
        }
    }

    /// The bytes a second that came in the last `limit`; none for a request that just started.
    fn pace(&self, now: Instant, limit: Duration) -> Option<f64> {
        let arrived = self.0.lock();
        let time = now.duration_since(arrived.start).min(limit);
        (time >= limit / 5).then(|| arrived.since(now - time) as f64 / time.as_secs_f64())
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
    progress: Arc<Progress>,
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
        let progress = Arc::new(Progress::default());
        let (method, url, params) = (self.method, self.url, self.params);
        if method == Method::Get {
            Server::with(url, self.limit(), |server, _| {
                server.running.retain(|progress| progress.strong_count() > 0);
                server.running.push(Arc::downgrade(&progress));
            });
        }
        let answer = {
            let (headers, progress) = (headers.clone(), Arc::clone(&progress));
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

    fn limit(&self) -> Duration {
        Duration::from_millis(self.params.stalled_after_ms)
    }

    /// Why `flight`, which is on its way for longer than the limit, is to be sent again, if it is.
    fn stuck(&self, flight: &Flight<'_>) -> Option<&'static str> {
        let (limit, now) = (self.limit(), Instant::now());
        let (last, left) = {
            let arrived = flight.progress.0.lock();
            let left = arrived.head.as_ref().and_then(|head| rest(head, arrived.body));
            (arrived.last, left)
        };
        if now.duration_since(last) >= limit {
            return Some("Nothing came");
        }
        if self.method != Method::Get {
            return None;
        }
        let pace = flight.progress.pace(now, limit)?;
        // what is nearly done is waited for
        if left.is_some_and(|left| (left.end + 1 - left.start) as f64 <= pace * limit.as_secs_f64()) {
            return None;
        }
        let others = Server::with(self.url, limit, |server, now| server.pace(&flight.progress, limit, now))?;
        (pace * STARVED < others).then_some("Next to nothing came")
    }

    /// `flight` ended with `result`: the answer to the request, with what came before it.
    fn finish(&self, flight: Flight<'_>, result: Result<Response, RequestError>) -> Result<Response, RequestError> {
        self.report(&flight, result.as_ref());
        let response = result?;
        let received = flight.progress.0.lock().received;
        if self.method == Method::Get && response.status < 300 && received >= MIN_COMPARED_BYTES {
            let pace = received as f64 / flight.tick.elapsed().as_secs_f64().max(1e-6);
            Server::with(self.url, self.limit(), |server, now| {
                server.finished.push_back((now, pace));
                if server.finished.len() > FINISHED {
                    server.finished.pop_front();
                }
            });
        }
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
        let limit = self.limit();
        let mut flight = self.start(self.headers.to_vec(), None, false);
        let mut look = Instant::now() + limit;
        loop {
            if let Ok(result) = tokio::time::timeout_at(look, flight.answer.as_mut()).await {
                return self.finish(flight, result);
            }
            let Some(why) = self.stuck(&flight) else {
                look = Instant::now() + limit / 10;
                continue;
            };
            let Some(extra) = Extra::take(self.url, limit) else {
                // its turn comes when one of the others ends
                look = Instant::now() + limit / 20;
                continue;
            };
            if !retries.again_when_stalled(self.params) {
                drop(extra);
                let result = flight.answer.as_mut().await;
                return self.finish(flight, result);
            }
            let again = self.again(&flight);
            match self.race(flight, again, &extra, why).await {
                Raced::Ended(result) => return result,
                Raced::Stays(first) => {
                    flight = first;
                    look = Instant::now() + limit;
                }
                Raced::Replaced(again) => {
                    look = again.tick + limit;
                    flight = again;
                }
            }
        }
    }

    /// The first of two requests that is done or clearly ahead: `stuck`, or `again`, which was sent after it.
    async fn race(&self, mut stuck: Flight<'a>, mut again: Flight<'a>, extra: &Extra, why: &str) -> Raced<'a> {
        enum First {
            Stuck(Option<Result<Response, RequestError>>),
            Again(Option<Result<Response, RequestError>>),
        }
        let limit = self.limit();
        let before = stuck.progress.0.lock().received;
        let got = |flight: &Flight<'_>, before: u64| flight.progress.0.lock().received - before;
        let mut timer = Box::pin(tokio::time::sleep(limit));
        let first = poll_fn(|cx| {
            if let Poll::Ready(result) = stuck.answer.as_mut().poll(cx) {
                return Poll::Ready(First::Stuck(Some(result)));
            }
            if let Poll::Ready(result) = again.answer.as_mut().poll(cx) {
                return Poll::Ready(First::Again(Some(result)));
            }
            let (has, new) = (stuck.has(), again.has());
            if new >= has + AHEAD {
                return Poll::Ready(First::Again(None));
            }
            if got(&stuck, before) >= got(&again, 0) + AHEAD {
                return Poll::Ready(First::Stuck(None));
            }
            // neither is clearly ahead for long
            while timer.as_mut().poll(cx).is_ready() {
                let now = Instant::now();
                timer.as_mut().reset(now + limit);
                let since = got(&stuck, before);
                if new > has && got(&again, 0) > since * FASTER {
                    return Poll::Ready(First::Again(None));
                }
                // while neither moves, the server may be slow to answer; and the new one may be catching up
                let late = |flight: &Flight<'_>| flight.progress.0.lock().since(now - limit);
                // two that get about as much are both waited for, but not to load a large file twice
                if late(&stuck) > late(&again) * FASTER || since >= AHEAD {
                    return Poll::Ready(First::Stuck(None));
                }
            }
            Poll::Pending
        })
        .await;
        let (stalled, not_needed) = (
            RequestError(format!(
                "{why} for {} ms, the request was sent again",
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
                Raced::Replaced(again)
            }
            First::Stuck(None) => {
                self.report(&again, Err(&not_needed));
                Raced::Stays(stuck)
            }
            First::Again(None) => {
                self.report(&stuck, Err(&stalled));
                Raced::Replaced(again)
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
                Raced::Stays(stuck)
            }
        }
    }
}

enum Raced<'a> {
    Ended(Result<Response, RequestError>),
    /// The first request is waited for on.
    Stays(Flight<'a>),
    /// The new one is waited for in its place.
    Replaced(Flight<'a>),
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

    /// The bytes of the answer that are there, those of the requests before this one included where it continues them.
    fn has(&self) -> u64 {
        let before = || (self.begun.iter().flat_map(|begun| &begun.chunks)).map(|chunk| chunk.len() as u64);
        let arrived = self.progress.0.lock();
        match (&arrived.head, &self.begun) {
            (None, _) => before().sum(),
            // an error is judged when all of it is there
            (Some(head), _) if head.status >= 300 || !self.accepts(head) => 0,
            (Some(head), Some(begun)) if begun.fits(head) == Fits::Continues => before().sum::<u64>() + arrived.body,
            _ => arrived.body,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::client::{Counters, request, request_here};
    use crate::test_server::TestServer;
    use parking_lot::MutexGuard;
    use pintaildb_common::file_system::HttpCounters;
    use std::cell::RefCell;
    use std::io::{Read, Write};
    use std::sync::atomic::Ordering::SeqCst;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};
    use tokio::task::JoinHandle;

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

    /// A clock that stands still while there is something to do, for requests over connections in memory.
    ///
    /// The requests go through the client as all do. But how long an answer takes is what the test says, however busy the
    /// machine is.
    struct Clock {
        runtime: tokio::runtime::Runtime,
        world: World,
    }

    /// What requests on this thread use in place of the network and of [`SERVERS`].
    #[derive(Clone)]
    struct World {
        servers: &'static Servers,
        /// takes a connection to a port
        accept: Arc<dyn Fn(u16, DuplexStream)>,
    }

    thread_local! {
        static WORLD: RefCell<Option<World>> = const { RefCell::new(None) };
    }

    /// [`SERVERS`], and in its place those of the [`World`] on a thread that has one.
    #[derive(Default)]
    pub(super) struct Servers(pub Mutex<BTreeMap<String, Server>>);

    impl Servers {
        pub fn lock(&'static self) -> MutexGuard<'static, BTreeMap<String, Server>> {
            let own = WORLD.with_borrow(|world| world.as_ref().map(|world| world.servers));
            own.unwrap_or(self).0.lock()
        }
    }

    /// A connection to `port` in the [`World`] of this thread, if it has one.
    pub(crate) fn connect(port: u16) -> Option<DuplexStream> {
        let world = WORLD.with_borrow(Clone::clone)?;
        let (client, server) = tokio::io::duplex(1 << 20);
        (world.accept)(port, server);
        Some(client)
    }

    impl Clock {
        fn new(accept: impl Fn(u16, DuplexStream) + 'static) -> Self {
            Self {
                // one thread, which is the test's: `WORLD` is known there alone
                runtime: tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .start_paused(true)
                    .build()
                    .unwrap(),
                world: World {
                    servers: Box::leak(Box::default()),
                    accept: Arc::new(accept),
                },
            }
        }

        /// The clock of requests to `servers`.
        fn of(servers: &[&TestServer]) -> Self {
            let servers: Vec<TestServer> = servers.iter().map(|server| (*server).clone()).collect();
            Self::new(move |port, stream| {
                let server = servers.iter().find(|server| server.port == port).unwrap().clone();
                tokio::spawn(async move { serve(&server, stream).await });
            })
        }

        /// What `requests` gives, with all requests in it by this clock. It may take ten minutes, which are over at once.
        fn run<T>(&self, requests: impl Future<Output = T>) -> T {
            WORLD.set(Some(self.world.clone()));
            let limited = async { tokio::time::timeout(Duration::from_secs(600), requests).await };
            let result = self
                .runtime
                .block_on(limited)
                .expect("the requests end within ten minutes");
            WORLD.set(None);
            result
        }

        /// What `requests` gives, while `other` goes on beside it and ends too.
        fn run_beside<T>(
            &self,
            other: impl Future<Output = ()> + Send + 'static,
            requests: impl Future<Output = T>,
        ) -> T {
            self.run(async {
                let other = tokio::spawn(other);
                let result = requests.await;
                other.await.unwrap();
                result
            })
        }

        /// [`crate::client::request`] by this clock.
        fn request(
            &self,
            method: Method,
            url: &str,
            headers: &[(String, String)],
            params: &HttpParams,
        ) -> Result<Response, RequestError> {
            self.run(request_here(
                method,
                url.into(),
                headers.to_vec(),
                Bytes::new(),
                params.clone(),
            ))
        }
    }

    /// Waits for `what` to be there, by the [`Clock`].
    async fn until(what: &str, there: impl Fn() -> bool) {
        let start = Instant::now();
        while !there() {
            assert!(start.elapsed() < Duration::from_secs(60), "waited for {what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Answers the requests that come over `stream` as `server` does, except that what its [`Behaviour`] says of time
    /// (`hang_next`, `trickle` and `get_delay_ms`) is by the [`Clock`].
    ///
    /// [`Behaviour`]: crate::test_server::Behaviour
    async fn serve(server: &TestServer, stream: DuplexStream) -> std::io::Result<()> {
        /// A connection with one request, which takes the answer.
        struct One<'a>(&'a [u8], &'a mut Vec<u8>);
        impl Read for One<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                Read::read(&mut self.0, buffer)
            }
        }
        impl Write for One<'_> {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                Write::write(&mut self.1, bytes)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let behaviour = &server.behaviour;
        let mut stream = BufReader::new(stream);
        loop {
            let (mut request, mut length) = (String::new(), 0);
            while !request.ends_with("\r\n\r\n") {
                let start = request.len();
                if stream.read_line(&mut request).await? == 0 {
                    return Ok(());
                }
                if let Some(value) = request[start..].to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            let (get, mut request) = (request.starts_with("GET "), request.into_bytes());
            let body = request.len();
            request.resize(body + length, 0);
            stream.read_exact(&mut request[body..]).await?;

            let delay = behaviour.get_delay_ms.load(SeqCst);
            // nothing else runs on this thread meanwhile
            let hang = behaviour.hang_next.lock().unwrap().take();
            let trickle = behaviour.trickle.lock().unwrap().take();
            behaviour.get_delay_ms.store(0, SeqCst);
            let mut answer = Vec::new();
            server.serve(One(&request, &mut answer));
            behaviour.get_delay_ms.store(delay, SeqCst);
            *behaviour.trickle.lock().unwrap() = trickle;
            let body = answer.windows(4).position(|bytes| bytes == b"\r\n\r\n").unwrap() + 4;
            // an answer to HEAD has no body to stop in
            let head = request.starts_with(b"HEAD ");
            let (hang, stops) = match hang {
                Some((after, left)) if left > 0 && !(head && after.is_some()) => (
                    Some((after, left - 1)),
                    Some(after.map_or(0, |bytes| (body + bytes).min(answer.len()))),
                ),
                hang => (hang, None),
            };
            *behaviour.hang_next.lock().unwrap() = hang;
            if get && delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay as u64)).await;
            }
            if let Some(sent) = stops {
                stream.write_all(&answer[..sent]).await?;
                behaviour.hanging.fetch_add(1, SeqCst);
                // until the client closes the connection
                let _ = tokio::io::copy(&mut stream, &mut tokio::io::sink()).await;
                behaviour.hanging.fetch_sub(1, SeqCst);
                return Ok(());
            }
            let Some((piece, wait)) = trickle else {
                stream.write_all(&answer).await?;
                continue;
            };
            stream.write_all(&answer[..body]).await?;
            for bytes in answer[body..].chunks(piece) {
                tokio::time::sleep(Duration::from_millis(wait)).await;
                stream.write_all(bytes).await?;
            }
        }
    }

    fn hang(server: &TestServer, after: Option<usize>, times: usize) {
        *server.behaviour.hang_next.lock().unwrap() = Some((after, times));
    }

    #[test]
    fn a_request_that_gets_no_answer_is_sent_again() {
        let server = server();
        let clock = Clock::of(&[&server]);
        let counters = Arc::new(HttpCounters::default());
        let params = HttpParams {
            counters: Counters(Some(Arc::clone(&counters))),
            ..params()
        };
        let start = clock.run(async { Instant::now() });
        hang(&server, None, 1);
        let response = clock
            .request(Method::Get, &server.url("f"), &range("100-199"), &params)
            .unwrap();
        assert_eq!((response.status, &response.body[..]), (206, &data(0)[100..200]));
        assert_eq!(asked(&server), ["bytes=100-199", "bytes=100-199"]);
        assert_eq!(
            (counters.get.load(SeqCst), counters.bytes_received.load(SeqCst)),
            (2, 100)
        );
        hang(&server, None, 1);
        let response = clock.request(Method::Head, &server.url("f"), &[], &params).unwrap();
        assert_eq!(response.header("content-length"), Some("40000"));
        assert_eq!(server.behaviour.heads.load(SeqCst), 2);
        assert!(
            clock.run(async { start.elapsed() }) < Duration::from_secs(20),
            "waited for http_timeout"
        );
    }

    /// Most of these tests are by a [`Clock`], this one is not. A busy machine may need more repeats, and only that.
    #[test]
    fn over_the_network_too() {
        let server = server();
        for after in [None, Some(1000)] {
            let before = asked(&server).len();
            hang(&server, after, 1);
            let response = request(Method::Get, &server.url("f"), &range("5000-19999"), &params()).unwrap();
            assert_eq!((response.status, &response.body[..]), (206, &data(0)[5000..20_000]));
            assert!(asked(&server).len() >= before + 2);
        }
    }

    #[test]
    fn only_what_did_not_arrive_is_asked_for_again() {
        let server = server();
        let clock = Clock::of(&[&server]);
        // twice stuck after 1000 bytes
        hang(&server, Some(1000), 2);
        let response = clock
            .request(Method::Get, &server.url("f"), &range("5000-19999"), &params())
            .unwrap();
        assert_eq!((response.status, &response.body[..]), (206, &data(0)[5000..20_000]));
        assert_eq!(response.header("content-range"), Some("bytes 5000-19999/40000"));
        assert_eq!(
            asked(&server),
            ["bytes=5000-19999", "bytes=6000-19999", "bytes=7000-19999"]
        );
        // a request for the whole file
        hang(&server, Some(1000), 1);
        let response = clock.request(Method::Get, &server.url("f"), &[], &params()).unwrap();
        assert_eq!((response.status, &response.body[..]), (200, &data(0)[..]));
        assert_eq!(asked(&server)[3..], ["", "bytes=1000-39999"]);
    }

    /// Each of them starts at the URL the client named, and has its credentials there alone.
    #[test]
    fn what_is_sent_again_takes_no_credentials_to_another_server() {
        let (first, other) = (server(), server());
        let clock = Clock::of(&[&first, &other]);
        let redirects = &first.behaviour.redirects;
        redirects.lock().unwrap().insert("/moved".into(), other.url("f"));
        let mut headers = range("5000-19999");
        for name in ["Authorization", "X-Api-Key"] {
            headers.push((name.to_string(), "secret".to_string()));
        }
        for (after, ranges) in [
            (None, ["bytes=5000-19999", "bytes=5000-19999"]),
            (Some(1000), ["bytes=5000-19999", "bytes=6000-19999"]),
        ] {
            hang(&other, after, 1);
            let response = clock
                .request(Method::Get, &first.url("moved"), &headers, &params())
                .unwrap();
            assert_eq!((response.status, &response.body[..]), (206, &data(0)[5000..20_000]));
            assert_eq!(
                (asked(&first), asked(&other)),
                (ranges.map(String::from).to_vec(), ranges.map(String::from).to_vec())
            );
            for (server, secrets) in [(&first, 2), (&other, 0)] {
                for (_, headers) in std::mem::take(&mut *server.behaviour.requests.lock().unwrap()) {
                    let sent = headers.iter().filter(|(_, value)| value == "secret").count();
                    assert_eq!(sent, secrets, "{headers:?}");
                }
            }
        }
    }

    #[test]
    fn all_is_asked_for_again_where_the_rest_may_not_fit() {
        let server = server();
        let clock = Clock::of(&[&server]);
        // a signature that names the range
        let mut signed = range("5000-19999");
        for authorization in [
            "SharedKey a:b",
            "AWS4-HMAC-SHA256 Credential=c, SignedHeaders=host;range, Signature=s",
        ] {
            signed.push(("Authorization".to_string(), authorization.to_string()));
            hang(&server, Some(1000), 1);
            let response = clock
                .request(Method::Get, &server.url("f"), &signed, &params())
                .unwrap();
            assert_eq!(response.body[..], data(0)[5000..20_000]);
            signed.pop();
        }
        // one in the URL
        for query in [
            "X-Amz-SignedHeaders=host%3Brange&X-Amz-Signature=s",
            "a=b&X-Goog-SignedHeaders=host;range",
        ] {
            hang(&server, Some(1000), 1);
            let response = clock
                .request(Method::Get, &server.url(&format!("f?{query}")), &signed, &params())
                .unwrap();
            assert_eq!(response.body[..], data(0)[5000..20_000]);
        }
        // no ETag
        server.behaviour.no_validators.store(true, SeqCst);
        hang(&server, Some(1000), 1);
        let response = clock
            .request(Method::Get, &server.url("f"), &signed, &params())
            .unwrap();
        assert_eq!(response.body[..], data(0)[5000..20_000]);
        assert_eq!(asked(&server), ["bytes=5000-19999"; 10]);
        server.behaviour.no_validators.store(false, SeqCst);
        // a server that takes no notice of ranges sends all, which is taken
        server.behaviour.ignore_ranges.store(true, SeqCst);
        hang(&server, Some(1000), 1);
        let response = clock.request(Method::Get, &server.url("f"), &[], &params()).unwrap();
        assert_eq!((response.status, &response.body[..]), (200, &data(0)[..]));
    }

    #[test]
    fn two_versions_of_a_file_are_not_joined() {
        let server = server();
        let clock = Clock::of(&[&server]);
        hang(&server, Some(1000), 1);
        let change = {
            let server = server.clone();
            async move {
                until("a request", || server.behaviour.gets.load(SeqCst) > 0).await;
                let mut etags = server.behaviour.etags.lock().unwrap();
                server.put("f", data(99));
                etags.insert("/f".to_string(), "\"v2\"".to_string());
            }
        };
        let params = HttpParams { timeout: 2, ..params() };
        let request = request_here(Method::Get, server.url("f"), range("5000-19999"), Bytes::new(), params);
        let response = clock.run_beside(change, request).unwrap();
        assert_eq!(response.header("etag"), Some("\"v2\""));
        assert_eq!(response.body[..], data(99)[5000..20_000]);
    }

    #[test]
    fn what_is_merely_slow_is_waited_for() {
        let server = server();
        let clock = Clock::of(&[&server]);
        // steady, for four times as long as a request may be silent
        *server.behaviour.trickle.lock().unwrap() = Some((1000, 30));
        let response = clock.request(Method::Get, &server.url("f"), &[], &params()).unwrap();
        assert_eq!(response.body[..], data(0)[..]);
        assert_eq!(asked(&server).len(), 1);
        // a server that takes long to answer each request is asked once more, not again and again, and the first
        // answer is taken
        *server.behaviour.trickle.lock().unwrap() = None;
        server.behaviour.get_delay_ms.store(4 * STALLED_AFTER as usize, SeqCst);
        let start = clock.run(async { Instant::now() });
        let response = clock.request(Method::Get, &server.url("f"), &[], &params()).unwrap();
        assert_eq!(response.body[..], data(0)[..]);
        let took = clock.run(async { start.elapsed() });
        assert!(took < Duration::from_millis(5 * STALLED_AFTER), "{took:?}");
        assert_eq!(asked(&server).len(), 3);
    }

    /// The first request is slow to be answered, and each repeat gets `answer` at once (none: the connection is
    /// closed). The first one's answer is the result; how many repeats there were.
    fn repeats_that_get(answer: Option<&'static str>) -> usize {
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accept = {
            let asked = Arc::clone(&asked);
            move |_, stream| {
                let first = asked.fetch_add(1, SeqCst) == 0;
                tokio::spawn(async move {
                    let (mut stream, mut line) = (BufReader::new(stream), String::new());
                    while stream.read_line(&mut line).await.unwrap() > 2 {}
                    let answer = if first {
                        tokio::time::sleep(Duration::from_millis(3 * STALLED_AFTER + STALLED_AFTER / 2)).await;
                        Some("200 OK\r\nContent-Length: 5\r\n\r\nfirst")
                    } else {
                        answer
                    };
                    if let Some(answer) = answer {
                        let _ = stream.write_all(format!("HTTP/1.1 {answer}").as_bytes()).await;
                    }
                });
            }
        };
        let params = HttpParams {
            // not to the idle connections, which other servers of this name would share
            keep_alive: false,
            ..params()
        };
        let clock = Clock::new(accept);
        let response = clock.request(Method::Get, "http://slow.test/f", &[], &params).unwrap();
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
        for (after, repeat) in [(None, "bytes=0-9999"), (Some(1000), "bytes=1000-9999")] {
            let server = server();
            let clock = Clock::of(&[&server]);
            hang(&server, after, 1);
            let refuse = {
                let server = server.clone();
                async move {
                    until("a stuck answer", || server.behaviour.hanging.load(SeqCst) > 0).await;
                    *server.behaviour.credentials.lock().unwrap() = Some(crate::test_server::S3Credentials::default());
                }
            };
            let request = request_here(Method::Get, server.url("f"), range("0-9999"), Bytes::new(), params());
            let response = clock.run_beside(refuse, request).unwrap();
            assert_eq!(response.status, 403, "{after:?}");
            // at once, not when the first has failed too
            assert_eq!(asked(&server), ["bytes=0-9999", repeat]);
        }
    }

    #[test]
    fn an_answer_of_unknown_length_is_asked_for_whole() {
        let server = server();
        let clock = Clock::of(&[&server]);
        server.behaviour.chunked.store(true, SeqCst);
        // the file changes while the first answer is stuck: nothing of that is in the result
        hang(&server, Some(5000), 1);
        let change = {
            let server = server.clone();
            async move {
                until("a stuck answer", || server.behaviour.hanging.load(SeqCst) > 0).await;
                server.put("f", data(99));
            }
        };
        let request = request_here(Method::Get, server.url("f"), Vec::new(), Bytes::new(), params());
        let response = clock.run_beside(change, request).unwrap();
        assert_eq!(response.header("content-length"), None);
        assert_eq!(response.body[..], data(99)[..]);
        assert_eq!(asked(&server), ["", ""]);
    }

    /// Asks for `count` answers at once.
    fn at_once(
        server: &TestServer,
        params: &HttpParams,
        count: usize,
    ) -> Vec<JoinHandle<Result<Response, RequestError>>> {
        let request = |_| {
            request_here(
                Method::Get,
                server.url("f"),
                range("0-99"),
                Bytes::new(),
                params.clone(),
            )
        };
        (0..count).map(|index| tokio::spawn(request(index))).collect()
    }

    #[test]
    fn a_dead_line_gets_few_requests_more() {
        const COUNT: usize = 30;
        let server = server();
        let params = HttpParams { timeout: 3, ..params() };
        Clock::of(&[&server]).run(async {
            hang(&server, None, usize::MAX);
            let answers = at_once(&server, &params, COUNT);
            // all are long stuck, and not yet given up
            tokio::time::sleep(Duration::from_millis(2000)).await;
            assert_eq!(server.behaviour.hanging.load(SeqCst), COUNT + MOST_EXTRA);
            assert_eq!(asked(&server).len(), COUNT + MOST_EXTRA);
            // the line is back
            *server.behaviour.hang_next.lock().unwrap() = None;
            for answer in answers {
                assert_eq!(answer.await.unwrap().unwrap().body[..], data(0)[..100]);
            }
            // where only the requests are stuck and not the line, all take their turn
            let start = Instant::now();
            let before = asked(&server).len();
            hang(&server, None, COUNT);
            for answer in at_once(&server, &params, COUNT) {
                assert_eq!(answer.await.unwrap().unwrap().body[..], data(0)[..100]);
            }
            assert_eq!(asked(&server).len() - before, 2 * COUNT);
            assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
            let servers = SERVERS.lock();
            assert!(
                servers
                    .get(server.url("").trim_end_matches('/'))
                    .is_none_or(|known| known.extra == 0)
            );
        });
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
                if start.elapsed() > Duration::from_secs(25) {
                    // or the query would go on, and the test with it
                    handle.interrupt();
                    panic!("waited for {count} stuck requests");
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        std::thread::scope(|scope| {
            let query = scope.spawn(|| {
                let state = InterruptState {
                    handle: Some(handle.clone()),
                    ..Default::default()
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
        let clock = Clock::of(&[&server]);
        hang(&server, None, 1);
        let none = HttpParams {
            retries: 0,
            timeout: 1,
            ..params()
        };
        let error = clock.request(Method::Get, &server.url("f"), &[], &none).unwrap_err();
        assert_eq!((error.0.as_str(), asked(&server).len()), ("Timeout", 1));
        // each time stuck a little later: three more, and then what http_timeout says
        let server = self::server();
        let clock = Clock::of(&[&server]);
        hang(&server, Some(10), usize::MAX);
        let some = HttpParams {
            retries: 3,
            timeout: 1,
            ..params()
        };
        assert!(clock.request(Method::Get, &server.url("f"), &[], &some).is_err());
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
            let body = Bytes::from_static(b"x");
            let error = Clock::of(&[&server]).run(request_here(method, server.url("g"), Vec::new(), body, params));
            assert_eq!(error.unwrap_err().0, "Timeout");
            // a PUT once more after http_timeout, as ever
            assert_eq!(asked(&server).len(), sent, "{method:?}");
        }
    }

    /// A server whose answers come at a pace of their own, by a [`Clock`].
    struct Paced {
        clock: Clock,
        /// the path and range of each request
        asked: Asked,
    }

    type Asked = Arc<Mutex<Vec<(String, String)>>>;

    impl Paced {
        /// `pace` says, of the request to a path that came as its `n`th (from 0), what is sent `after` that many
        /// milliseconds: how many bytes, and how long to wait after them. Files are `size` bytes long.
        fn start(size: usize, pace: impl Fn(&str, usize, u128) -> (usize, u64) + Send + Sync + 'static) -> Self {
            let (pace, asked) = (Arc::new(pace), Asked::default());
            let accept = {
                let asked = Arc::clone(&asked);
                move |_, stream| {
                    let (pace, asked) = (Arc::clone(&pace), Arc::clone(&asked));
                    // it ends with an error when the client drops the connection
                    tokio::spawn(async move { Self::answer(stream, size, &*pace, &asked).await });
                }
            };
            Self {
                clock: Clock::new(accept),
                asked,
            }
        }

        /// The answers to the requests that come over `stream`.
        async fn answer(
            stream: DuplexStream,
            size: usize,
            pace: &(impl Fn(&str, usize, u128) -> (usize, u64) + Sync),
            asked: &Asked,
        ) -> std::io::Result<()> {
            let mut stream = BufReader::new(stream);
            loop {
                let (mut path, mut range) = (String::new(), None);
                loop {
                    let mut line = String::new();
                    if stream.read_line(&mut line).await? == 0 {
                        return Ok(());
                    }
                    let line = line.trim().to_ascii_lowercase();
                    if path.is_empty() {
                        path = line.split(' ').nth(1).unwrap().trim_start_matches('/').to_string();
                    } else if let Some(bytes) = line.strip_prefix("range: bytes=") {
                        range = Some(bytes.to_string());
                    } else if line.is_empty() {
                        break;
                    }
                }
                let n = {
                    let mut asked = asked.lock();
                    asked.push((path.clone(), range.clone().unwrap_or_default()));
                    asked.iter().filter(|(other, _)| *other == path).count() - 1
                };
                let (from, to) = range.as_deref().map_or((0, size), |range| {
                    let (from, to) = range.split_once('-').unwrap();
                    (from.parse().unwrap(), to.parse::<usize>().unwrap() + 1)
                });
                let status = if range.is_some() {
                    "206 Partial Content"
                } else {
                    "200 OK"
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Range: bytes {from}-{}/{size}\r\n\
                     ETag: \"a\"\r\n\r\n",
                    to - from,
                    to - 1
                );
                stream.write_all(head.as_bytes()).await?;
                let (body, start, mut at) = (paced_body(size), Instant::now(), from);
                while at < to {
                    let (bytes, wait) = pace(&path, n, start.elapsed().as_millis());
                    let end = (at + bytes).min(to);
                    stream.write_all(&body[at..end]).await?;
                    at = end;
                    tokio::time::sleep(Duration::from_millis(wait)).await;
                }
            }
        }

        /// The first `bytes` bytes of a file.
        async fn get(path: String, bytes: usize) -> Bytes {
            let (url, range) = (format!("http://paced.test/{path}"), range(&format!("0-{}", bytes - 1)));
            let params = HttpParams {
                // not to the idle connections, which other servers of this name would share
                keep_alive: false,
                ..params()
            };
            let request = request_here(Method::Get, url, range, Bytes::new(), params);
            request.await.unwrap().body
        }

        /// Reads the files at once; how long each took.
        fn read(&self, size: usize, paths: &[&str]) -> Vec<Duration> {
            self.clock.run(async {
                let reads: Vec<_> = (paths.iter())
                    .map(|path| {
                        let path = path.to_string();
                        tokio::spawn(async move {
                            let start = Instant::now();
                            let body = Self::get(path.clone(), size).await;
                            assert!(body[..] == paced_body(size)[..], "the bytes of {path}");
                            start.elapsed()
                        })
                    })
                    .collect();
                let mut took = Vec::new();
                for read in reads {
                    took.push(read.await.unwrap());
                }
                took
            })
        }

        /// The ranges asked for of a path.
        fn ranges(&self, path: &str) -> Vec<String> {
            let asked = self.asked.lock();
            asked
                .iter()
                .filter(|(other, _)| other == path)
                .map(|(_, range)| range.clone())
                .collect()
        }
    }

    fn paced_body(size: usize) -> Vec<u8> {
        (0..size).map(|i| (i * 7 + i / 251) as u8).collect()
    }

    const FAST: (usize, u64) = (20_000, 5);
    const STEADY: (usize, u64) = (20_000, 50);
    /// It would take 20 seconds for 400 kB.
    const NEXT_TO_NOTHING: (usize, u64) = (1000, 50);
    const SIX: [&str; 6] = ["a", "b", "c", "d", "e", "f"];

    #[test]
    fn a_read_that_gets_next_to_nothing_is_sent_again() {
        // while the others go on, and when it is the last that is left
        for others in [STEADY, FAST] {
            let server = Paced::start(400_000, move |path, n, _| match (path, n) {
                ("a", 0) => NEXT_TO_NOTHING,
                _ => others,
            });
            let took = server.read(400_000, &SIX);
            assert!(took[0] < Duration::from_secs(6), "{took:?}");
            let asked = server.ranges("a");
            assert_eq!(asked.len(), 2, "{asked:?}");
            assert!(asked[1] != asked[0] && asked[1].ends_with("-399999"), "{asked:?}");
            assert_eq!(server.asked.lock().len(), SIX.len() + 1);
        }
    }

    #[test]
    fn reads_that_are_all_slow_are_left_alone() {
        // a slow line, or a server that gives each connection as little; and a line that gets slow after it was fast
        for before in [false, true] {
            let server = Paced::start(100_000, |path, _, _| if path.len() > 1 { FAST } else { (5000, 50) });
            if before {
                server.read(100_000, &["aa", "bb", "cc", "dd", "ee", "ff"]);
            }
            server.read(100_000, &SIX);
            for path in SIX {
                assert_eq!(server.ranges(path).len(), 1, "{path}, fast before: {before}");
            }
        }
    }

    #[test]
    fn a_slow_start_is_no_reason_to_ask_again() {
        // all of them start slowly
        let slow_start = |after: u128, then| if after < 900 { NEXT_TO_NOTHING } else { then };
        // not `FAST`: one that starts a few milliseconds after the others would look starved beside them
        let server = Paced::start(400_000, move |_, _, after| slow_start(after, STEADY));
        server.read(400_000, &SIX);
        assert_eq!(server.asked.lock().len(), SIX.len());
        // one does, and is asked for once more at most; the first goes on meanwhile, though the repeat gets a little more
        let server = Paced::start(400_000, move |path, n, after| match (path, n) {
            ("a", 0) => slow_start(after, FAST),
            ("a", _) => (1100, 50),
            _ => FAST,
        });
        let took = server.read(400_000, &SIX);
        assert!(took[0] < Duration::from_secs(6), "{took:?}");
        assert!(server.ranges("a").len() <= 2, "{:?}", server.ranges("a"));
    }

    #[test]
    fn of_two_that_crawl_alike_none_is_dropped() {
        // the repeat gets a little less than the first, or a little more; it is the first that recovers
        for repeat in [800, 1200] {
            let server = Paced::start(400_000, move |path, n, after| match (path, n) {
                ("a", 0) if after < 1500 => NEXT_TO_NOTHING,
                ("a", 1..) => (repeat, 50),
                _ => FAST,
            });
            let took = server.read(400_000, &SIX);
            // the repeat alone would take more than 16 seconds
            assert!(took[0] < Duration::from_secs(6), "{repeat}: {took:?}");
            assert_eq!(server.ranges("a").len(), 2, "{repeat}: {:?}", server.ranges("a"));
        }
    }

    #[test]
    fn a_repeat_that_is_no_faster_does_not_load_all_again() {
        // each gets 400 kB a second, a small part of what the others do
        let server = Paced::start(
            1_600_000,
            |path, _, _| if path == "a" { (10_000, 25) } else { (400_000, 5) },
        );
        server.read(1_600_000, &SIX);
        // the first repeat was dropped on the way, or there would be no second
        assert!(server.ranges("a").len() > 2, "{:?}", server.ranges("a"));
    }

    #[test]
    fn a_large_read_beside_small_ones_is_left_alone() {
        let server = Paced::start(100_000, |_, _, _| (5000, 50));
        server.clock.run(async {
            let large = tokio::spawn(Paced::get("large".to_string(), 100_000));
            while !large.is_finished() {
                assert_eq!(Paced::get("small".to_string(), 1000).await.len(), 1000);
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(large.await.unwrap()[..] == paced_body(100_000)[..]);
        });
        assert_eq!(server.ranges("large").len(), 1);
    }

    #[test]
    fn a_repeat_that_starves_too_does_not_end_the_first() {
        // the first gets a fifteenth of what the others do, and is done in two seconds; its repeats stop at once
        let server = Paced::start(100_000, |path, n, _| match (path, n) {
            ("a", 0) => (2500, 50),
            ("a", _) => (1, 60_000),
            _ => (40_000, 5),
        });
        let took = server.read(100_000, &SIX);
        assert!(took[0] < Duration::from_secs(6), "{took:?}");
        assert!((2..=4).contains(&server.ranges("a").len()), "{:?}", server.ranges("a"));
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
