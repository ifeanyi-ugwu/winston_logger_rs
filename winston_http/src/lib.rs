//! HTTP transport for winston.
//!
//! POSTs log entries to an HTTP endpoint as JSON: one entry as an object, several
//! as an array. The Logger's queue batches entries that are waiting, so a burst
//! becomes one request and a quiet service sends each entry as it arrives. The
//! transport keeps no buffer of its own, so an `Err` leaves nothing queued here
//! and [`Retry`](winston_transport::Retry) can repeat the call. An `Err` from a
//! timeout or a lost answer does not prove the endpoint stored nothing, so a
//! repeat can deliver an entry twice. Each entry carries an `_id` for the
//! receiver to deduplicate on. It is derived from the level, message and fields,
//! so identical entries share one. An entry with its own `_id` field is sent
//! with that value instead.
//!
//! # Runtime requirement
//!
//! Requests run on a tokio runtime. The transport keeps the runtime that is
//! current when it is built, or else the one current at the first write that has
//! one, and sends through it from whichever executor drives the Logger. If that
//! runtime has shut down, the next write moves to the runtime running at that
//! moment, and fails with a permanent error when there is none. A request in
//! flight at the shutdown is sent again on the new runtime, so without
//! [`Retry`](winston_transport::Retry) the endpoint can receive it twice. The
//! runtime needs its time and IO drivers (`enable_all`): without them the request
//! task panics and the write fails with a permanent error that says so. Dropping
//! a write aborts its request. Construct the Logger with [`tokio_spawner`] to run
//! its per-transport task on tokio too:
//!
//! ```no_run
//! use winston::Logger;
//! use winston_http::HttpTransport;
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let logger = Logger::new_with_spawner(None, winston_http::tokio_spawner());
//!     logger.add_transport(HttpTransport::builder().url("https://...").build()?)?;
//!     logger.close_async().await;
//!     Ok(())
//! }
//! ```
//!
//! A current-thread runtime runs a request only while its thread is driving the
//! runtime. A write awaited while that thread is blocked, as with the synchronous
//! `Logger::close` and `Logger::flush`, or idle, never progresses, and the
//! request timeout cannot fire. Use `Logger::close_async` there, or a
//! multi-thread runtime.
//!
//! # Errors
//!
//! A non-2xx answer is an [`HttpError`] that carries the status and any
//! `Retry-After` delay; reach it with `TransportError::downcast_ref`. Redirects
//! are never followed, whatever the client configuration: a followed redirect
//! turns the POST into a GET without its body. A 3xx is an error. A 3xx and a 4xx
//! other than 408 and 429 are permanent. A request that cannot be built, and the
//! runtime failures [above](#runtime-requirement), are permanent too. Other
//! failures are transient. No error text contains the URL.
//!
//! Each request waits at most the [timeout](HttpTransportOptions::timeout). Once
//! [`Retry`](winston_transport::Retry)'s window is spent, every queued batch still
//! gets one attempt unless a delay the endpoint asked for is still running, so
//! closing against an endpoint that hangs takes roughly the `Retry` limit plus the
//! number of queued batches times the timeout. Keep the timeout well below the
//! `Retry` limit.

use logform::{FormattedEntry, LogInfo};
use reqwest::{
    header::{HeaderMap, HeaderValue, RETRY_AFTER},
    redirect, Client, ClientBuilder,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    error::Error,
    fmt,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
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
    /// On a transient error [`Retry`](winston_transport::Retry) waits that long if it
    /// fits in what is left of its window. A longer delay is not waited out: the
    /// write returns the error, and later writes do not reach the endpoint until
    /// the delay has passed. A delay over one hour counts as one hour.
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
struct RequestPanicked;

impl fmt::Display for RequestPanicked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "the request task panicked; the tokio runtime needs its time and IO drivers, \
             so build it with `enable_all`",
        )
    }
}

impl Error for RequestPanicked {}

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

/// Adjusts the `reqwest` client the transport builds.
type ConfigureClient = Arc<dyn Fn(ClientBuilder) -> ClientBuilder + Send + Sync>;

/// The settings [`HttpTransport::new`] takes. [`HttpTransport::builder`] fills the
/// same fields and needs only those that differ from the default.
#[derive(Clone)]
pub struct HttpTransportOptions {
    /// The endpoint every entry is POSTed to, as an absolute `http` or `https` URL.
    /// Redirects are not followed, so give the final address. Credentials in the URL
    /// (`https://user:password@host`) are sent as basic authentication, unless
    /// [`headers`](HttpTransportOptions::headers) sets `Authorization`.
    pub url: String,
    /// Headers sent with every request, such as an API key. `Content-Type` is
    /// `application/json` unless this map sets its own, which is then the only one
    /// sent. Names and values are not checked at build: an invalid one makes every
    /// write fail with a permanent error. An `Authorization` entry replaces the
    /// credentials in the URL.
    pub headers: Option<HashMap<String, String>>,
    /// Timeout for each request. Defaults to 10 seconds. It is applied after
    /// [`configure_client`](HttpTransportOptions::configure_client), so a timeout
    /// set there is replaced.
    pub timeout: Option<Duration>,
    /// Adjusts the client before it is built, for a private CA, a proxy or a
    /// connection pool setting. The transport then turns redirects off and sets
    /// the timeout, replacing whatever the closure chose for either. The type is
    /// `reqwest` 0.12's, so the caller needs that version.
    pub configure_client: Option<ConfigureClient>,
}

/// What a request needs, cheap to clone into a spawned task or an ingest handle.
#[derive(Clone)]
struct Sender {
    client: Client,
    url: String,
    headers: Option<HashMap<String, String>>,
    runtime: Arc<Mutex<Option<Handle>>>,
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

        let mut request = self.client.post(&self.url).body(body);
        if let Some(headers) = &self.headers {
            let headers = HeaderMap::try_from(headers).map_err(TransportError::permanent)?;
            // `headers` replaces the Authorization that reqwest derives from the URL;
            // `header` would append a second one.
            request = request.headers(headers);
        }
        let mut request = request
            .build()
            .map_err(|e| TransportError::permanent(RequestError(e.without_url())))?;
        request
            .headers_mut()
            .entry(reqwest::header::CONTENT_TYPE)
            .or_insert(HeaderValue::from_static("application/json"));

        let response = self.execute(request).await?;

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
            match retry_after {
                Some(delay) => TransportError::other(err).with_retry_after(delay),
                None => TransportError::other(err),
            }
        })
    }

    /// Sends `request` on a tokio runtime, whichever executor polls this. The task
    /// is aborted if this future is dropped, so a cancelled write does not
    /// deliver later.
    async fn execute(&self, request: reqwest::Request) -> TransportResult<reqwest::Response> {
        let first = self
            .runtime()
            .ok_or_else(|| TransportError::permanent(NoRuntime))?;
        let again = request.try_clone();

        let outcome = match self.spawn_on(&first, request).await {
            // The runtime the transport was built in has shut down. Another one
            // may be running the Logger now.
            Err(e) if e.is_cancelled() => match (again, self.replace_runtime()) {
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
            Err(e) if e.is_panic() => Err(TransportError::permanent(RequestPanicked)),
            Err(_) => Err(TransportError::other(SendAborted)),
        }
    }

    /// The runtime requests go to: the one found by an earlier write, else the one
    /// running now, which is then kept.
    fn runtime(&self) -> Option<Handle> {
        let mut slot = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Handle::try_current().ok();
        }
        slot.clone()
    }

    /// Moves to the runtime running now, after the kept one shut down.
    fn replace_runtime(&self) -> Option<Handle> {
        let current = Handle::try_current().ok()?;
        let mut slot = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        *slot = Some(current.clone());
        Some(current)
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

/// Sends entries to an HTTP endpoint as JSON. The [crate docs](crate) describe the
/// wire format, the runtime it needs and its errors.
///
/// It sends the structured entry, not the line a format rendered. It is
/// [`Medium::Remote`], so by default a full queue drops the newest entry. Entries
/// that wait in the queue go out together, up to 64 in one request. A failed request
/// is not retried here; wrap the transport in [`Retry`](winston_transport::Retry) for
/// that.
///
/// It is [`Ingestible`] but has no query handle. An ingest handle shares the
/// client, headers and runtime, sends each batch as one request and sends nothing
/// for an empty one.
pub struct HttpTransport {
    sender: Sender,
}

/// Why [`HttpTransportBuilder::build`] refused to build a transport.
#[derive(Debug)]
#[non_exhaustive]
pub enum BuildError {
    /// No URL was set.
    MissingUrl,
    /// The URL does not parse, or its scheme is not `http` or `https`. The reason
    /// never repeats the URL.
    InvalidUrl(String),
    /// The `reqwest` client could not be built, for example from a setting made in
    /// [`configure_client`](HttpTransportBuilder::configure_client).
    Client(reqwest::Error),
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BuildError::MissingUrl => f.write_str("the HTTP transport needs a URL"),
            BuildError::InvalidUrl(reason) => {
                write!(f, "the HTTP transport URL is invalid: {reason}")
            }
            BuildError::Client(_) => f.write_str("the HTTP client could not be built"),
        }
    }
}

impl Error for BuildError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            BuildError::Client(e) => Some(e),
            _ => None,
        }
    }
}

impl HttpTransport {
    /// Builds a transport from `options`. [`builder`](Self::builder) reaches the same
    /// result.
    ///
    /// Nothing is sent. The transport keeps the tokio runtime that is current, if
    /// there is one. None is needed for this call; see the
    /// [runtime requirement](crate#runtime-requirement).
    ///
    /// # Errors
    ///
    /// A [`BuildError`] if the URL is empty, does not parse or is not `http` or
    /// `https`, or if the client cannot be built.
    pub fn new(options: HttpTransportOptions) -> Result<Self, BuildError> {
        if options.url.is_empty() {
            return Err(BuildError::MissingUrl);
        }
        let url =
            reqwest::Url::parse(&options.url).map_err(|e| BuildError::InvalidUrl(e.to_string()))?;
        if !matches!(url.scheme(), "http" | "https") {
            // The scheme is left out of the reason: in `user:password@host` it is the user name.
            return Err(BuildError::InvalidUrl(
                "it must start with http:// or https://".to_string(),
            ));
        }
        let mut client = ClientBuilder::new();
        if let Some(configure) = &options.configure_client {
            client = configure(client);
        }
        // A followed redirect turns the POST into a GET without its body, so
        // redirects stay off whatever the closure chose.
        let client = client
            .redirect(redirect::Policy::none())
            .timeout(options.timeout.unwrap_or(DEFAULT_TIMEOUT))
            .build()
            .map_err(|e| BuildError::Client(e.without_url()))?;

        Ok(Self {
            sender: Sender {
                client,
                url: options.url,
                headers: options.headers,
                runtime: Arc::new(Mutex::new(Handle::try_current().ok())),
            },
        })
    }

    /// Starts a builder. Only [`url`](HttpTransportBuilder::url) is required.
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

/// Settings for an [`HttpTransport`], from [`HttpTransport::builder`]. Nothing is
/// checked until [`build`](Self::build).
pub struct HttpTransportBuilder {
    options: HttpTransportOptions,
}

impl Default for HttpTransportBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpTransportBuilder {
    /// A builder with no URL, no extra headers, a 10 s timeout and the `reqwest`
    /// client's defaults, except that redirects are off. The same as
    /// [`HttpTransport::builder`].
    pub fn new() -> Self {
        Self {
            options: HttpTransportOptions {
                url: String::new(),
                headers: None,
                timeout: None,
                configure_client: None,
            },
        }
    }

    /// Sets the [endpoint](HttpTransportOptions::url). Required.
    pub fn url(mut self, url: &str) -> Self {
        self.options.url = url.to_string();
        self
    }

    /// Sets the [headers](HttpTransportOptions::headers) of every request. A second
    /// call replaces the whole map.
    pub fn headers(mut self, headers: HashMap<String, String>) -> Self {
        self.options.headers = Some(headers);
        self
    }

    /// The longest each request may take, 10 s by default. It limits one attempt, not
    /// the total across retries, and replaces a timeout set in
    /// [`configure_client`](Self::configure_client). Keep it well below the
    /// [`Retry`](winston_transport::Retry) limit, for the reason under
    /// [errors](crate#errors). The endpoint may have stored the entries of a request
    /// that timed out.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.options.timeout = Some(timeout);
        self
    }

    /// Adjusts the client the transport builds, for example to trust a private CA:
    ///
    /// ```no_run
    /// # use winston_http::HttpTransport;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let ca = reqwest::Certificate::from_pem(&std::fs::read("ca.pem")?)?;
    /// let transport = HttpTransport::builder()
    ///     .url("https://logs.internal/ingest")
    ///     .configure_client(move |client| client.add_root_certificate(ca.clone()))
    ///     .build()?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Redirects stay off and the timeout is the transport's, whatever `configure`
    /// sets for them. [`build`](HttpTransportBuilder::build) returns
    /// [`BuildError::Client`] if the configured client cannot be built.
    pub fn configure_client(
        mut self,
        configure: impl Fn(ClientBuilder) -> ClientBuilder + Send + Sync + 'static,
    ) -> Self {
        self.options.configure_client = Some(Arc::new(configure));
        self
    }

    /// Builds the transport, or says why it cannot be built.
    ///
    /// The URL needs an `http` or `https` scheme. `localhost:8080/logs` is
    /// refused, because it parses with `localhost` as its scheme.
    pub fn build(self) -> Result<HttpTransport, BuildError> {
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
/// ```no_run
/// use winston::Logger;
/// use winston_http::HttpTransport;
///
/// #[tokio::main]
/// async fn main() -> Result<(), Box<dyn std::error::Error>> {
///     let logger = Logger::new_with_spawner(None, winston_http::tokio_spawner());
///     logger.add_transport(HttpTransport::builder().url("https://...").build()?)?;
///     logger.close_async().await;
///     Ok(())
/// }
/// ```
///
/// Must be called from inside a tokio runtime — panics otherwise.
///
/// The Logger's transport tasks are cancelled when that runtime shuts down,
/// without writing what is queued or calling the transport's `close`. Close the
/// Logger before then.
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

        let transport = HttpTransport::builder().url(&url_of(port)).build().unwrap();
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
        let mut transport = HttpTransport::builder().url(&url_of(port)).build().unwrap();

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
        let mut transport = retrying(HttpTransport::builder().url(&url_of(port)).build().unwrap());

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
        let mut transport = HttpTransport::builder().url(&url_of(port)).build().unwrap();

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
            .build()
            .unwrap();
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
        let transport = HttpTransport::builder().url(&url_of(port)).build().unwrap();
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
            .build()
            .unwrap();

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
        let mut transport = retrying(HttpTransport::builder().url(&url_of(port)).build().unwrap());

        let err = transport.log(entry("a")).await.expect_err("400");

        assert!(err.is_permanent());
        assert_eq!(err.downcast_ref::<HttpError>().map(|e| e.status), Some(400));
        assert_eq!(seen.lock().unwrap().len(), 1, "no second attempt");
    }

    #[tokio::test]
    async fn a_server_error_is_transient() {
        let (port, _) = scripted_server(vec![(503, vec![])]);
        let mut transport = HttpTransport::builder().url(&url_of(port)).build().unwrap();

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
        let mut transport = HttpTransport::builder().url(&url_of(port)).build().unwrap();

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
    async fn retry_waits_as_long_as_the_endpoint_asks() {
        let (port, seen) = scripted_server(vec![(429, vec![("Retry-After", "1".to_string())])]);
        let transport = HttpTransport::builder().url(&url_of(port)).build().unwrap();

        let started = std::time::Instant::now();
        retrying(transport)
            .log(entry("a"))
            .await
            .expect("delivered");

        assert!(started.elapsed() >= Duration::from_secs(1));
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_delay_longer_than_the_window_stops_the_requests() {
        let (port, seen) = scripted_server(vec![(429, vec![("Retry-After", "60".to_string())])]);
        let mut transport = retrying(HttpTransport::builder().url(&url_of(port)).build().unwrap());

        for message in ["a", "b"] {
            let err = transport.log(entry(message)).await.expect_err("429");
            assert_eq!(err.downcast_ref::<HttpError>().map(|e| e.status), Some(429));
        }

        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_error_does_not_carry_the_url() {
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let url = format!("http://user:pw@127.0.0.1:{port}/ingest?token=SECRET");
        let mut transport = HttpTransport::builder().url(&url).build().unwrap();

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

    /// Accepts connections and never answers. The returned streams keep them open.
    fn hanging_server() -> (u16, Arc<Mutex<Vec<std::net::TcpStream>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let held = Arc::new(Mutex::new(Vec::new()));
        let keep = held.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                keep.lock().unwrap().push(stream);
            }
        });
        (port, held)
    }

    #[tokio::test]
    async fn a_request_that_never_answers_times_out() {
        let (port, _held) = hanging_server();
        let mut transport = HttpTransport::builder()
            .url(&url_of(port))
            .timeout(Duration::from_millis(150))
            .build()
            .unwrap();

        let err = tokio::time::timeout(Duration::from_secs(5), transport.log(entry("a")))
            .await
            .expect("the transport bounded its own request")
            .expect_err("timeout");

        assert!(!err.is_permanent());
    }

    #[tokio::test]
    async fn a_configured_client_is_used() {
        let (port, seen) = scripted_server(vec![]);
        let mut transport = HttpTransport::builder()
            .url(&url_of(port))
            .configure_client(|client| {
                let mut defaults = reqwest::header::HeaderMap::new();
                defaults.insert("x-from-client", "yes".parse().unwrap());
                client.default_headers(defaults)
            })
            .build()
            .unwrap();

        transport.log(entry("a")).await.expect("log");

        assert_eq!(seen.lock().unwrap()[0].headers["x-from-client"], "yes");
    }

    #[tokio::test]
    async fn a_configured_timeout_gives_way_to_the_transports() {
        let (port, _held) = hanging_server();
        let mut transport = HttpTransport::builder()
            .url(&url_of(port))
            .timeout(Duration::from_millis(150))
            .configure_client(|client| client.timeout(Duration::from_secs(3600)))
            .build()
            .unwrap();

        let err = tokio::time::timeout(Duration::from_secs(5), transport.log(entry("a")))
            .await
            .expect("the transport's timeout applied")
            .expect_err("timeout");

        assert!(!err.is_permanent());
    }

    #[tokio::test]
    async fn a_url_with_a_fragment_is_delivered() {
        let (port, seen) = scripted_server(vec![]);
        let mut transport = HttpTransport::builder()
            .url(&format!("{}/a#frag", url_of(port)))
            .build()
            .unwrap();

        transport.log(entry("a")).await.expect("log");

        assert_eq!(messages(&seen.lock().unwrap()), ["a"]);
    }

    #[tokio::test]
    async fn a_redirect_to_the_same_url_is_an_error_whatever_the_configured_policy() {
        let (port, seen) = scripted_server(vec![(302, vec![("Location", "/".to_string())])]);
        let mut transport = HttpTransport::builder()
            .url(&url_of(port))
            .configure_client(|client| client.redirect(redirect::Policy::limited(5)))
            .build()
            .unwrap();

        let err = transport.log(entry("a")).await.expect_err("302");

        assert!(err.is_permanent());
        assert_eq!(err.downcast_ref::<HttpError>().map(|e| e.status), Some(302));
        assert_eq!(seen.lock().unwrap().len(), 1, "the redirect was followed");
    }

    #[tokio::test]
    async fn a_307_never_reaches_the_second_host_whatever_the_configured_policy() {
        let (target_port, target) = scripted_server(vec![]);
        let location = format!("{}/moved", url_of(target_port));
        let (port, _) = scripted_server(vec![(307, vec![("Location", location)])]);
        let mut headers = HashMap::new();
        headers.insert("X-Api-Key".to_string(), "secret".to_string());
        let mut transport = HttpTransport::builder()
            .url(&url_of(port))
            .headers(headers)
            .configure_client(|client| client.redirect(redirect::Policy::limited(5)))
            .build()
            .unwrap();

        let err = transport.log(entry("a")).await.expect_err("307");

        assert!(err.is_permanent());
        assert!(
            target.lock().unwrap().is_empty(),
            "the second host was reached"
        );
    }

    #[tokio::test]
    async fn a_request_that_cannot_be_built_is_permanent_and_names_no_url() {
        let mut headers = HashMap::new();
        headers.insert("bad header".to_string(), "x".to_string());
        let mut transport = HttpTransport::builder()
            .url("http://127.0.0.1:1/?token=SECRET")
            .headers(headers)
            .build()
            .unwrap();

        let err = transport
            .log(entry("a"))
            .await
            .expect_err("bad header name");

        assert!(err.is_permanent());
        assert!(!format!("{err} {err:?}").contains("SECRET"), "{err:?}");
    }

    #[tokio::test]
    async fn a_request_the_client_refuses_is_permanent_and_names_no_url() {
        let mut transport = HttpTransport::builder()
            .url("http://127.0.0.1:1/?token=SECRET")
            .configure_client(|client| client.https_only(true))
            .build()
            .unwrap();

        let err = transport.log(entry("a")).await.expect_err("https only");

        assert!(err.is_permanent());
        assert!(!format!("{err} {err:?}").contains("SECRET"), "{err:?}");
    }

    #[test]
    fn a_runtime_found_by_the_first_write_serves_later_writes_from_any_executor() {
        let (port, seen) = scripted_server(vec![]);
        let mut transport = HttpTransport::builder().url(&url_of(port)).build().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();

        runtime
            .block_on(transport.log(entry("first")))
            .expect("first write inside a runtime");
        futures::executor::block_on(transport.log(entry("second")))
            .expect("second write from another executor");

        assert_eq!(messages(&seen.lock().unwrap()), ["first", "second"]);
    }

    #[test]
    fn a_runtime_without_drivers_gives_a_permanent_error_naming_enable_all() {
        let (port, _) = scripted_server(vec![]);
        let bare = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let mut transport =
            bare.block_on(async { HttpTransport::builder().url(&url_of(port)).build().unwrap() });

        let err = futures::executor::block_on(transport.log(entry("a"))).expect_err("panicked");

        assert!(err.is_permanent());
        assert!(err.to_string().contains("enable_all"), "{err}");
    }

    #[test]
    fn a_write_with_no_runtime_is_a_permanent_error() {
        let (port, _) = scripted_server(vec![]);
        let mut transport = HttpTransport::builder().url(&url_of(port)).build().unwrap();

        let err = futures::executor::block_on(transport.log(entry("a"))).expect_err("no runtime");

        assert!(err.is_permanent());
        assert!(err.to_string().contains("tokio runtime"), "{err}");
    }

    #[test]
    fn a_transport_built_in_a_runtime_sends_from_another_executor() {
        let (port, seen) = scripted_server(vec![]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mut transport = runtime
            .block_on(async { HttpTransport::builder().url(&url_of(port)).build().unwrap() });

        futures::executor::block_on(transport.log(entry("a"))).expect("log");

        assert_eq!(messages(&seen.lock().unwrap()), ["a"]);
    }

    #[tokio::test]
    async fn retry_recovers_a_failed_write_on_the_tokio_spawner() {
        let (port, seen) = scripted_server(vec![(503, vec![]), (503, vec![])]);
        let transport = retrying(HttpTransport::builder().url(&url_of(port)).build().unwrap());
        let stream = WritableStream::builder(TransportSink(transport))
            .strategy(CountQueuingStrategy::new(8))
            .spawn(test_spawner);
        let (_locked, writer) = stream.get_writer().expect("get_writer");

        writer.write(entry("a")).await.expect("write");
        writer.close().await.expect("close");

        assert_eq!(messages(&seen.lock().unwrap()), ["a"]);
    }

    #[test]
    fn a_write_after_its_runtime_shut_down_uses_the_runtime_that_is_running() {
        let (port, seen) = scripted_server(vec![]);
        let built_in = tokio::runtime::Runtime::new().unwrap();
        let mut transport = built_in
            .block_on(async { HttpTransport::builder().url(&url_of(port)).build().unwrap() });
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
        let mut transport = built_in
            .block_on(async { HttpTransport::builder().url(&url_of(port)).build().unwrap() });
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
        let mut transport = HttpTransport::builder().url(&url_of(port)).build().unwrap();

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
            .build()
            .unwrap();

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

    #[tokio::test]
    async fn an_authorization_header_replaces_the_credentials_in_the_url() {
        for name in ["Authorization", "authorization"] {
            let (port, seen) = scripted_server(vec![]);
            let mut transport = HttpTransport::builder()
                .url(&format!("http://u:p@127.0.0.1:{port}"))
                .headers(HashMap::from([(name.to_string(), "Bearer x".to_string())]))
                .build()
                .unwrap();

            transport.log(entry("a")).await.expect("log");

            let seen = seen.lock().unwrap();
            let sent: Vec<_> = seen[0]
                .raw_headers
                .iter()
                .filter(|(k, _)| k == "authorization")
                .map(|(_, v)| v.as_str())
                .collect();
            assert_eq!(sent, ["Bearer x"]);
        }
    }

    #[tokio::test]
    async fn credentials_in_the_url_are_sent_as_basic_auth() {
        let (port, seen) = scripted_server(vec![]);
        let mut transport = HttpTransport::builder()
            .url(&format!("http://u:p@127.0.0.1:{port}"))
            .headers(HashMap::from([("X-Other".to_string(), "1".to_string())]))
            .build()
            .unwrap();

        transport.log(entry("a")).await.expect("log");

        assert_eq!(
            seen.lock().unwrap()[0].headers["authorization"],
            "Basic dTpw"
        );
    }

    #[test]
    fn a_missing_url_is_a_build_error() {
        let err = HttpTransport::builder().build().err().expect("no url");

        assert!(matches!(err, BuildError::MissingUrl), "{err:?}");
    }

    #[test]
    fn a_url_that_is_not_http_is_a_build_error_that_does_not_repeat_it() {
        for url in [
            "localhost:8080/logs?token=secret",
            "ftp://127.0.0.1/?token=secret",
            "mailto:ops@example.com?token=secret",
            "secret:pw@logs.internal/ingest",
        ] {
            let err = HttpTransport::builder()
                .url(url)
                .build()
                .err()
                .unwrap_or_else(|| panic!("{url} was accepted"));

            assert!(matches!(err, BuildError::InvalidUrl(_)), "{url}: {err:?}");
            assert!(
                !format!("{err} {err:?}").contains("secret"),
                "{url}: {err:?}"
            );
        }
    }

    #[test]
    fn an_invalid_url_is_a_build_error_that_does_not_repeat_it() {
        let err = HttpTransport::builder()
            .url("//user:SECRET@")
            .build()
            .err()
            .expect("relative url");

        assert!(matches!(err, BuildError::InvalidUrl(_)), "{err:?}");
        assert!(!format!("{err} {err:?}").contains("SECRET"));
    }

    #[test]
    fn a_client_that_cannot_be_built_is_a_build_error_with_its_cause() {
        let err = HttpTransport::builder()
            .url("http://127.0.0.1:1/?token=SECRET")
            .configure_client(|client| client.use_preconfigured_tls(0u8))
            .build()
            .err()
            .expect("unusable tls config");

        assert!(matches!(err, BuildError::Client(_)), "{err:?}");
        assert!(err.source().is_some());
        let mut text = format!("{err} {err:?}");
        let mut source = err.source();
        while let Some(e) = source {
            text.push_str(&format!(" {e} {e:?}"));
            source = e.source();
        }
        assert!(!text.contains("SECRET"), "{text}");
    }
}
