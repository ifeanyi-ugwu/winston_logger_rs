//! HTTP transport for winston.
//!
//! POSTs log entries to an HTTP endpoint as JSON: one entry as an object, several
//! as an array. The Logger's queue batches entries that are waiting, so a burst
//! becomes one request and a quiet service sends each entry as it arrives. The
//! transport keeps no buffer of its own, so an `Err` leaves nothing queued here
//! and [`Retry`](winston_transport::Retry) can repeat the call. An `Err` from a
//! timeout or a lost answer does not prove the endpoint stored nothing, so a
//! repeat can deliver an entry twice. Each entry carries a content-derived `_id`
//! for the receiver to deduplicate on.
//!
//! # Runtime requirement
//!
//! Requests run on a tokio runtime. The transport captures the current runtime
//! when it is built, or at its first write if it was built outside one, and
//! sends through it from whichever executor drives the Logger. If that runtime
//! has shut down, a write uses the runtime running at that moment. Without a
//! runtime at either point a write fails with a permanent error. Dropping a write
//! aborts its request. Construct the Logger with [`tokio_spawner`] to run its
//! per-transport task on tokio too:
//!
//! ```ignore
//! let logger = Logger::new_with_spawner(None, winston_http::tokio_spawner());
//! logger.add_transport(HttpTransport::builder().url("https://...").build());
//! ```
//!
//! A transport built inside a current-thread runtime sends on that runtime's
//! thread. Blocking the thread while a write is in flight, as the synchronous
//! `Logger::close` and `Logger::flush` do, leaves the request unable to run, and
//! its timeout cannot fire. Use `Logger::close_async` there.
//!
//! # Errors
//!
//! A non-2xx answer is an [`HttpError`] that carries the status and any
//! `Retry-After` delay; reach it with `TransportError::downcast_ref`. Redirects
//! are not followed: a client that follows them turns the POST into a GET and
//! drops the body, so a 3xx is an error, and so is an answer from a URL other than
//! the one requested, which a supplied client that follows redirects produces. A
//! 3xx and a 4xx other than 408 and 429 are permanent. Other failures are
//! transient, except a request that cannot be built, which is permanent. No error
//! text contains the URL.

use logform::{FormattedEntry, LogInfo};
use reqwest::{
    header::{HeaderValue, RETRY_AFTER},
    redirect, Client,
};
use serde_json::Value;
use std::{
    collections::HashMap, error::Error, fmt, future::Future, pin::Pin, sync::Arc, time::Duration,
};
use tokio::runtime::Handle;
use winston_transport::{
    content_id, DynIngestHandle, Ingestible, Medium, Transport, TransportError, TransportResult,
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// Flatten `entry` to JSON and stamp an `_id` field with its [`content_id`].
/// The endpoint can dedup on `_id` to make a re-POST (after a crash-retry on
/// the sender side) a no-op — that's how an HTTP target becomes idempotent.
/// If the endpoint ignores `_id`, the field is harmless.
fn flat_with_id(entry: &LogInfo) -> Value {
    let mut v = entry.to_flat_value();
    if let Value::Object(ref mut map) = v {
        map.entry("_id".to_string())
            .or_insert_with(|| Value::String(content_id(entry)));
    }
    v
}

/// The endpoint answered with a status other than 2xx.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpError {
    /// The HTTP status code.
    pub status: u16,
    /// The delay from a `Retry-After` header given in seconds. A date is ignored.
    /// [`Retry`](winston_transport::Retry) does not read it.
    pub retry_after: Option<Duration>,
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HTTP error: {}", self.status)
    }
}

impl Error for HttpError {}

/// A failure of the request itself, with the URL removed from its text.
#[derive(Debug)]
struct RequestError(reqwest::Error);

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl Error for RequestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.0.source()
    }
}

#[derive(Debug)]
struct NoRuntime;

impl fmt::Display for NoRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the HTTP transport needs a tokio runtime and none is running")
    }
}

impl Error for NoRuntime {}

#[derive(Debug)]
struct RuntimeGone;

impl fmt::Display for RuntimeGone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "the tokio runtime the HTTP transport was built in has shut down and none is running",
        )
    }
}

impl Error for RuntimeGone {}

#[derive(Debug)]
struct Redirected;

impl fmt::Display for Redirected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the endpoint redirected the request, which the transport does not follow")
    }
}

impl Error for Redirected {}

/// Aborts the request task when the write that spawned it is dropped.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Debug)]
struct SendAborted;

impl fmt::Display for SendAborted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the request task was cancelled before it finished")
    }
}

impl Error for SendAborted {}

fn is_permanent_status(status: u16) -> bool {
    (300..500).contains(&status) && status != 408 && status != 429
}

#[derive(Clone)]
pub struct HttpTransportOptions {
    pub url: String,
    pub headers: Option<HashMap<String, String>>,
    /// Per-request timeout. Defaults to 10 seconds. It is applied to each
    /// request, so it also bounds a supplied [`client`](HttpTransportOptions::client).
    pub timeout: Option<Duration>,
    /// A client to send with, for a private CA, a proxy or a connection pool
    /// shared with other code. The type is `reqwest` 0.12's, so the caller needs
    /// that version. A client that follows redirects is safe to use: the
    /// transport reports an answer from a different URL as a permanent error.
    /// Without one the transport builds its own, which does not follow redirects.
    pub client: Option<Client>,
}

/// What a request needs, cheap to clone into a spawned task or an ingest handle.
#[derive(Clone)]
struct Sender {
    client: Client,
    url: String,
    headers: Option<HashMap<String, String>>,
    timeout: Option<Duration>,
    runtime: Option<Handle>,
}

impl Sender {
    async fn post(&self, logs: &[LogInfo]) -> TransportResult<()> {
        if logs.is_empty() {
            return Ok(());
        }
        // One entry goes as an object and several as an array. Each carries an
        // `_id` so a dedup-aware endpoint absorbs a repeated POST.
        let body = if logs.len() == 1 {
            serde_json::to_vec(&flat_with_id(&logs[0]))
        } else {
            serde_json::to_vec(&logs.iter().map(flat_with_id).collect::<Vec<_>>())
        }
        .map_err(TransportError::permanent)?;

        let mut request = self
            .client
            .post(&self.url)
            .body(body)
            .timeout(self.timeout.unwrap_or(DEFAULT_TIMEOUT));
        if let Some(headers) = &self.headers {
            for (key, value) in headers {
                request = request.header(key, value);
            }
        }
        let mut request = request
            .build()
            .map_err(|e| TransportError::permanent(RequestError(e.without_url())))?;
        request
            .headers_mut()
            .entry(reqwest::header::CONTENT_TYPE)
            .or_insert(HeaderValue::from_static("application/json"));

        let requested = request.url().clone();
        let response = self.execute(request).await?;
        if response.url() != &requested {
            // A client that follows redirects has already turned the POST into a
            // GET without its body, so the answer says nothing about delivery.
            return Err(TransportError::permanent(Redirected));
        }

        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        let err = HttpError {
            status: status.as_u16(),
            retry_after,
        };
        Err(if is_permanent_status(err.status) {
            TransportError::permanent(err)
        } else {
            TransportError::other(err)
        })
    }

    /// Sends `request` on a tokio runtime, whichever executor polls this. The task
    /// is aborted if this future is dropped, so a cancelled write does not
    /// deliver later.
    async fn execute(&self, request: reqwest::Request) -> TransportResult<reqwest::Response> {
        let first = self
            .runtime
            .clone()
            .or_else(|| Handle::try_current().ok())
            .ok_or_else(|| TransportError::permanent(NoRuntime))?;
        let again = request.try_clone();

        let outcome = match self.spawn_on(&first, request).await {
            // The runtime the transport was built in has shut down. Another one
            // may be running the Logger now.
            Err(e) if e.is_cancelled() => match (again, Handle::try_current().ok()) {
                (Some(request), Some(current)) => self.spawn_on(&current, request).await,
                _ => return Err(TransportError::permanent(RuntimeGone)),
            },
            other => other,
        };
        match outcome {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(e)) => {
                let permanent = e.is_builder();
                let err = RequestError(e.without_url());
                Err(if permanent {
                    TransportError::permanent(err)
                } else {
                    TransportError::other(err)
                })
            }
            Err(e) if e.is_cancelled() => Err(TransportError::permanent(RuntimeGone)),
            Err(_) => Err(TransportError::other(SendAborted)),
        }
    }

    async fn spawn_on(
        &self,
        runtime: &Handle,
        request: reqwest::Request,
    ) -> Result<Result<reqwest::Response, reqwest::Error>, tokio::task::JoinError> {
        let client = self.client.clone();
        let mut task = AbortOnDrop(runtime.spawn(async move { client.execute(request).await }));
        (&mut task.0).await
    }
}

pub struct HttpTransport {
    sender: Sender,
}

impl HttpTransport {
    pub fn new(options: HttpTransportOptions) -> Self {
        let client = options.client.unwrap_or_else(|| {
            Client::builder()
                .timeout(options.timeout.unwrap_or(DEFAULT_TIMEOUT))
                .redirect(redirect::Policy::none())
                .build()
                .expect("Failed to build HTTP client")
        });

        Self {
            sender: Sender {
                client,
                url: options.url,
                headers: options.headers,
                timeout: options.timeout,
                runtime: Handle::try_current().ok(),
            },
        }
    }

    pub fn builder() -> HttpTransportBuilder {
        HttpTransportBuilder::new()
    }
}

impl Transport for HttpTransport {
    const MEDIUM: Medium = Medium::Remote;
    const BATCHED: bool = true;

    // No query — HTTP transport doesn't keep a local log store.

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        // HTTP ships the structured entry as JSON; the rendered string is unused.
        self.sender.post(&[entry.info]).await
    }

    async fn log_batch(&mut self, entries: Vec<FormattedEntry>) -> TransportResult<()> {
        let logs: Vec<LogInfo> = entries.into_iter().map(|e| e.info).collect();
        self.sender.post(&logs).await
    }
}

impl Ingestible for HttpTransport {
    fn ingest_handle(&self) -> Box<dyn DynIngestHandle> {
        Box::new(HttpIngestHandle {
            sender: self.sender.clone(),
        })
    }
}

/// Out-of-band ingest target. Each call POSTs the batch as a single JSON
/// payload, in the wire shape of the live transport's send.
struct HttpIngestHandle {
    sender: Sender,
}

impl DynIngestHandle for HttpIngestHandle {
    fn ingest<'s>(
        &'s self,
        logs: Vec<LogInfo>,
    ) -> Pin<Box<dyn Future<Output = TransportResult<()>> + Send + 's>> {
        Box::pin(async move { self.sender.post(&logs).await })
    }
}

pub struct HttpTransportBuilder {
    options: HttpTransportOptions,
}

impl Default for HttpTransportBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpTransportBuilder {
    pub fn new() -> Self {
        Self {
            options: HttpTransportOptions {
                url: String::new(),
                headers: None,
                timeout: None,
                client: None,
            },
        }
    }

    pub fn url(mut self, url: &str) -> Self {
        self.options.url = url.to_string();
        self
    }

    pub fn headers(mut self, headers: HashMap<String, String>) -> Self {
        self.options.headers = Some(headers);
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.options.timeout = Some(timeout);
        self
    }

    /// Send with `client` instead of a transport-built one.
    pub fn client(mut self, client: Client) -> Self {
        self.options.client = Some(client);
        self
    }

    pub fn build(self) -> HttpTransport {
        if self.options.url.is_empty() {
            panic!("URL is required for HTTP transport");
        }
        HttpTransport::new(self.options)
    }
}

/// The spawner type [`tokio_spawner`] returns, accepted by `Logger::new_with_spawner`.
pub type TokioSpawner =
    Arc<dyn Fn(Pin<Box<dyn Future<Output = ()> + Send + 'static>>) + Send + Sync>;

/// Returns a `SpawnFn` that schedules tasks onto the *current* tokio runtime.
///
/// Construct your `Logger` with this when registering an `HttpTransport`:
///
/// ```ignore
/// let logger = Logger::new_with_spawner(None, winston_http::tokio_spawner());
/// logger.add_transport(HttpTransport::builder().url("https://...").build());
/// ```
///
/// Must be called from inside a tokio runtime — panics otherwise.
pub fn tokio_spawner() -> TokioSpawner {
    let handle = tokio::runtime::Handle::current();
    Arc::new(move |fut| {
        handle.spawn(fut);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use logform::timestamp;
    #[allow(unused_imports)]
    use logform::Format;
    use serde_json::Value;
    use std::sync::Mutex;
    use std::{
        io::{BufRead, Read, Write},
        net::TcpListener,
        thread,
    };
    use whatwg_streams::{CountQueuingStrategy, WritableStream};
    use winston_streams::TransportSink;
    use winston_transport::Retry;

    /// What a scripted server saw of one request.
    #[derive(Clone, Debug)]
    struct Seen {
        status: u16,
        method: String,
        headers: HashMap<String, String>,
        raw_headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Seen {
        fn entries(&self) -> Vec<Value> {
            match serde_json::from_slice::<Value>(&self.body) {
                Ok(Value::Array(items)) => items,
                Ok(one) => vec![one],
                Err(_) => Vec::new(),
            }
        }
    }

    /// Answers requests in order with the scripted `(status, extra headers)`, then
    /// 200 once the script runs out.
    fn scripted_server(
        script: Vec<(u16, Vec<(&'static str, String)>)>,
    ) -> (u16, Arc<Mutex<Vec<Seen>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let script = Arc::new(Mutex::new(std::collections::VecDeque::from(script)));
        let recorded = seen.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                if reader.read_line(&mut request).is_err() {
                    continue;
                }
                let mut parts = request.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let mut headers = HashMap::new();
                let mut raw_headers = Vec::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        raw_headers.push((k.trim().to_lowercase(), v.trim().to_string()));
                        headers.insert(k.trim().to_lowercase(), v.trim().to_string());
                    }
                }
                let len = headers
                    .get("content-length")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0);
                let mut body = vec![0; len];
                let _ = reader.read_exact(&mut body);
                let (status, extra) = script.lock().unwrap().pop_front().unwrap_or((200, vec![]));
                recorded.lock().unwrap().push(Seen {
                    status,
                    method,
                    headers,
                    raw_headers,
                    body,
                });
                let mut response =
                    format!("HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n");
                for (k, v) in extra {
                    response.push_str(&format!("{k}: {v}\r\n"));
                }
                response.push_str("\r\n");
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        (port, seen)
    }

    fn entry(message: &str) -> FormattedEntry {
        FormattedEntry::new(LogInfo::new("info", message), None)
    }

    fn messages(seen: &[Seen]) -> Vec<String> {
        seen.iter()
            .filter(|s| s.status / 100 == 2)
            .flat_map(Seen::entries)
            .filter_map(|e| e["message"].as_str().map(String::from))
            .collect()
    }

    /// Spawner that schedules tasks onto the current tokio runtime. Same shape
    /// as `tokio_spawner()` but inlined so the helper doesn't need to be
    /// exported just for tests.
    fn test_spawner<F>(fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        tokio::spawn(fut);
    }

    fn url_of(port: u16) -> String {
        format!("http://127.0.0.1:{port}")
    }

    fn retrying(transport: HttpTransport) -> Retry<HttpTransport> {
        Retry::new(transport, Duration::from_secs(5)).initial_delay(Duration::from_millis(1))
    }

    #[tokio::test]
    async fn test_single_log_http_send() {
        let (port, seen) = scripted_server(vec![]);

        let transport = HttpTransport::builder().url(&url_of(port)).build();
        let stream = WritableStream::builder(TransportSink(transport))
            .strategy(CountQueuingStrategy::new(8))
            .spawn(test_spawner);
        let (_locked, writer) = stream.get_writer().expect("get_writer");

        let log = timestamp()
            .transform(LogInfo::new("info", "Test single log"))
            .unwrap();
        writer
            .write(FormattedEntry::new(log, None))
            .await
            .expect("write");
        writer.close().await.expect("close");

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let body = &seen[0].entries()[0];
        assert!(seen[0].body.starts_with(b"{"), "one entry is an object");
        assert_eq!(body["level"], "info");
        assert_eq!(body["message"], "Test single log");
    }

    #[tokio::test]
    async fn a_batch_is_one_post_carrying_every_entry() {
        let (port, seen) = scripted_server(vec![]);
        let mut transport = HttpTransport::builder().url(&url_of(port)).build();

        transport
            .log_batch(vec![entry("a"), entry("b"), entry("c")])
            .await
            .expect("log_batch");

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "one request per batch");
        assert!(
            seen[0].body.starts_with(b"["),
            "several entries are an array"
        );
        assert_eq!(messages(&seen), ["a", "b", "c"]);
    }

    #[test]
    fn the_transport_opts_into_queue_batching() {
        const { assert!(<HttpTransport as Transport>::BATCHED) };
    }

    #[tokio::test]
    async fn a_failed_batch_is_delivered_once_when_retried() {
        let (port, seen) = scripted_server(vec![(503, vec![])]);
        let mut transport = retrying(HttpTransport::builder().url(&url_of(port)).build());

        transport
            .log_batch(vec![entry("a"), entry("b"), entry("c")])
            .await
            .expect("retry delivers");

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "one failed attempt, one delivery");
        assert_eq!(messages(&seen), ["a", "b", "c"]);
    }

    #[tokio::test]
    async fn a_failed_log_leaves_nothing_for_the_next_call() {
        let (port, seen) = scripted_server(vec![(503, vec![])]);
        let mut transport = HttpTransport::builder().url(&url_of(port)).build();

        assert!(transport.log(entry("lost")).await.is_err());
        transport.log(entry("next")).await.expect("log");
        transport.flush().await.expect("flush");

        assert_eq!(messages(&seen.lock().unwrap()), ["next"]);
    }

    #[tokio::test]
    async fn test_http_headers() {
        let (port, seen) = scripted_server(vec![]);
        let mut headers = HashMap::new();
        headers.insert("X-Custom-Header".to_string(), "test-value".to_string());

        let mut transport = HttpTransport::builder()
            .url(&url_of(port))
            .headers(headers)
            .build();
        let log = timestamp()
            .transform(LogInfo::new("info", "Test with custom headers"))
            .unwrap();
        transport
            .log(FormattedEntry::new(log, None))
            .await
            .expect("log");

        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].method, "POST");
        assert_eq!(seen[0].headers["x-custom-header"], "test-value");
        assert_eq!(seen[0].headers["content-type"], "application/json");
        let body = &seen[0].entries()[0];
        assert_eq!(body["message"], "Test with custom headers");
        assert!(body.get("timestamp").is_some(), "timestamp at root level");
    }

    #[tokio::test]
    async fn ingest_handle_posts_batch() {
        let (port, seen) = scripted_server(vec![]);
        let transport = HttpTransport::builder().url(&url_of(port)).build();
        let handle = transport.ingest_handle();

        let a = LogInfo::new("info", "ingest a");
        let b = LogInfo::new("warn", "ingest b");
        handle.ingest(vec![a, b]).await.expect("ingest");

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(messages(&seen), ["ingest a", "ingest b"]);
    }

    #[tokio::test]
    async fn a_redirect_is_an_error_and_the_body_is_not_replayed_elsewhere() {
        let (target_port, target) = scripted_server(vec![]);
        let location = format!("{}/moved", url_of(target_port));
        let (port, origin) = scripted_server(vec![(302, vec![("Location", location)])]);
        let mut headers = HashMap::new();
        headers.insert("X-Api-Key".to_string(), "secret".to_string());
        let mut transport = HttpTransport::builder()
            .url(&url_of(port))
            .headers(headers)
            .build();

        let err = transport
            .log(entry("a"))
            .await
            .expect_err("302 is an error");

        assert!(err.is_permanent());
        assert_eq!(err.downcast_ref::<HttpError>().map(|e| e.status), Some(302));
        assert_eq!(origin.lock().unwrap().len(), 1);
        assert!(
            target.lock().unwrap().is_empty(),
            "the redirect was followed"
        );
    }

    #[tokio::test]
    async fn a_client_error_is_permanent_and_retry_does_not_repeat_it() {
        let (port, seen) = scripted_server(vec![(400, vec![]), (200, vec![])]);
        let mut transport = retrying(HttpTransport::builder().url(&url_of(port)).build());

        let err = transport.log(entry("a")).await.expect_err("400");

        assert!(err.is_permanent());
        assert_eq!(err.downcast_ref::<HttpError>().map(|e| e.status), Some(400));
        assert_eq!(seen.lock().unwrap().len(), 1, "no second attempt");
    }

    #[tokio::test]
    async fn a_server_error_is_transient() {
        let (port, _) = scripted_server(vec![(503, vec![])]);
        let mut transport = HttpTransport::builder().url(&url_of(port)).build();

        let err = transport.log(entry("a")).await.expect_err("503");

        assert!(!err.is_permanent());
        assert_eq!(err.downcast_ref::<HttpError>().map(|e| e.status), Some(503));
    }

    #[tokio::test]
    async fn too_many_requests_and_request_timeout_are_transient() {
        let (port, _) = scripted_server(vec![
            (429, vec![("Retry-After", "7".to_string())]),
            (408, vec![]),
        ]);
        let mut transport = HttpTransport::builder().url(&url_of(port)).build();

        let limited = transport.log(entry("a")).await.expect_err("429");
        let timed_out = transport.log(entry("a")).await.expect_err("408");

        assert!(!limited.is_permanent());
        assert!(!timed_out.is_permanent());
        assert_eq!(
            limited.downcast_ref::<HttpError>().unwrap().retry_after,
            Some(Duration::from_secs(7))
        );
    }

    #[tokio::test]
    async fn an_error_does_not_carry_the_url() {
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let url = format!("http://user:pw@127.0.0.1:{port}/ingest?token=SECRET");
        let mut transport = HttpTransport::builder().url(&url).build();

        let err = transport.log(entry("a")).await.expect_err("refused");

        assert!(!err.is_permanent());
        let mut text = format!("{err} {err:?}");
        let mut source = err.source();
        while let Some(e) = source {
            text.push_str(&format!(" {e} {e:?}"));
            source = e.source();
        }
        assert!(!text.contains("SECRET"), "{text}");
        assert!(!text.contains("pw"), "{text}");
    }

    #[tokio::test]
    async fn a_request_that_never_answers_times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let held = Arc::new(Mutex::new(Vec::new()));
        let keep = held.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                keep.lock().unwrap().push(stream);
            }
        });
        let mut transport = HttpTransport::builder()
            .url(&url_of(port))
            .timeout(Duration::from_millis(150))
            .build();

        let err = tokio::time::timeout(Duration::from_secs(5), transport.log(entry("a")))
            .await
            .expect("the transport bounded its own request")
            .expect_err("timeout");

        assert!(!err.is_permanent());
    }

    #[tokio::test]
    async fn a_supplied_client_is_used() {
        let (port, seen) = scripted_server(vec![]);
        let mut defaults = reqwest::header::HeaderMap::new();
        defaults.insert("x-from-client", "yes".parse().unwrap());
        let client = Client::builder().default_headers(defaults).build().unwrap();
        let mut transport = HttpTransport::builder()
            .url(&url_of(port))
            .client(client)
            .build();

        transport.log(entry("a")).await.expect("log");

        assert_eq!(seen.lock().unwrap()[0].headers["x-from-client"], "yes");
    }

    #[test]
    fn a_write_with_no_runtime_is_a_permanent_error() {
        let (port, _) = scripted_server(vec![]);
        let mut transport = HttpTransport::builder().url(&url_of(port)).build();

        let err = futures::executor::block_on(transport.log(entry("a"))).expect_err("no runtime");

        assert!(err.is_permanent());
        assert!(err.to_string().contains("tokio runtime"), "{err}");
    }

    #[test]
    fn a_transport_built_in_a_runtime_sends_from_another_executor() {
        let (port, seen) = scripted_server(vec![]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mut transport =
            runtime.block_on(async { HttpTransport::builder().url(&url_of(port)).build() });

        futures::executor::block_on(transport.log(entry("a"))).expect("log");

        assert_eq!(messages(&seen.lock().unwrap()), ["a"]);
    }

    #[tokio::test]
    async fn retry_recovers_a_failed_write_on_the_tokio_spawner() {
        let (port, seen) = scripted_server(vec![(503, vec![]), (503, vec![])]);
        let transport = retrying(HttpTransport::builder().url(&url_of(port)).build());
        let stream = WritableStream::builder(TransportSink(transport))
            .strategy(CountQueuingStrategy::new(8))
            .spawn(test_spawner);
        let (_locked, writer) = stream.get_writer().expect("get_writer");

        writer.write(entry("a")).await.expect("write");
        writer.close().await.expect("close");

        assert_eq!(messages(&seen.lock().unwrap()), ["a"]);
    }

    #[tokio::test]
    async fn a_client_that_follows_redirects_does_not_hide_a_lost_body() {
        let (target_port, target) = scripted_server(vec![]);
        let location = format!("{}/moved", url_of(target_port));
        let (port, _) = scripted_server(vec![(302, vec![("Location", location)])]);
        let mut transport = HttpTransport::builder()
            .url(&url_of(port))
            .client(Client::new())
            .build();

        let err = transport.log(entry("a")).await.expect_err("redirected");

        assert!(err.is_permanent());
        assert!(err.to_string().contains("redirected"), "{err}");
        let target = target.lock().unwrap();
        assert!(
            target.iter().all(|s| s.body.is_empty()),
            "the body moved on"
        );
    }

    #[test]
    fn a_write_after_its_runtime_shut_down_uses_the_runtime_that_is_running() {
        let (port, seen) = scripted_server(vec![]);
        let built_in = tokio::runtime::Runtime::new().unwrap();
        let mut transport =
            built_in.block_on(async { HttpTransport::builder().url(&url_of(port)).build() });
        drop(built_in);
        let running = tokio::runtime::Runtime::new().unwrap();

        running
            .block_on(transport.log(entry("a")))
            .expect("log through the live runtime");

        assert_eq!(messages(&seen.lock().unwrap()), ["a"]);
    }

    #[test]
    fn a_write_after_its_runtime_shut_down_with_none_running_is_permanent() {
        let (port, _) = scripted_server(vec![]);
        let built_in = tokio::runtime::Runtime::new().unwrap();
        let mut transport =
            built_in.block_on(async { HttpTransport::builder().url(&url_of(port)).build() });
        drop(built_in);

        let err = futures::executor::block_on(transport.log(entry("a"))).expect_err("gone");

        assert!(err.is_permanent());
        assert!(err.to_string().contains("shut down"), "{err}");
    }

    #[tokio::test]
    async fn dropping_a_write_cancels_its_request() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = closed.clone();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let flag = flag.clone();
                thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    // The request is read to its end, then the connection idles until
                    // the client hangs up.
                    while let Ok(n) = stream.read(&mut buf) {
                        if n == 0 {
                            flag.store(true, std::sync::atomic::Ordering::SeqCst);
                            break;
                        }
                    }
                });
            }
        });
        let mut transport = HttpTransport::builder().url(&url_of(port)).build();

        let dropped = tokio::time::timeout(Duration::from_millis(300), transport.log(entry("a")));
        assert!(dropped.await.is_err(), "the server never answers");

        for _ in 0..40 {
            if closed.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the request was still open 2 s after its write was dropped");
    }

    #[tokio::test]
    async fn a_caller_content_type_is_the_only_one_sent() {
        let (port, seen) = scripted_server(vec![]);
        let mut headers = HashMap::new();
        headers.insert(
            "Content-Type".to_string(),
            "application/vnd.api+json".to_string(),
        );
        let mut transport = HttpTransport::builder()
            .url(&url_of(port))
            .headers(headers)
            .build();

        transport.log(entry("a")).await.expect("log");

        let seen = seen.lock().unwrap();
        let types: Vec<_> = seen[0]
            .raw_headers
            .iter()
            .filter(|(k, _)| k == "content-type")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(types, ["application/vnd.api+json"]);
    }
}
