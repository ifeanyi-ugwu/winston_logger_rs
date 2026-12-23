use std::{error::Error, fmt, future::Future, pin::Pin, sync::Arc};

use logform::{FormattedEntry, LogInfo};
use whatwg_streams::{
    ReadableSource, ReadableStreamDefaultController, StreamError, StreamResult, WritableSink,
    WritableStreamDefaultController,
};

use crate::log_query::LogQuery;

/// Result type returned by transport operations (`log`, `flush`,
/// `close`, `ingest`, `QuerySource::next`).
pub type TransportResult<T> = Result<T, TransportError>;

/// Where a transport writes, which decides how a full queue is handled by
/// default. A transport that connects to a remote service opens the
/// connection on its first `log` and retries on the next, so a failed
/// connection recovers without a separate start phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Medium {
    /// A file, terminal or in-process buffer. A slow write is bounded by the
    /// local device, so the caller waits.
    Local,
    /// A network or database destination. A slow or unreachable service must
    /// not stall the application, so the newest entry is dropped.
    Remote,
}

/// Error returned by transport operations.
///
/// Wraps any `std::error::Error`. An `Err` from `log` is reported and counted by
/// the Logger and the transport keeps receiving entries; it does not end the
/// transport.
#[derive(Debug, Clone)]
pub struct TransportError(Arc<dyn Error + Send + Sync + 'static>);

impl TransportError {
    /// Wrap any error type.
    pub fn other<E>(e: E) -> Self
    where
        E: Error + Send + Sync + 'static,
    {
        TransportError(Arc::new(e))
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&*self.0, f)
    }
}

impl Error for TransportError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.0.source()
    }
}

#[derive(Debug)]
struct Message(String);

impl fmt::Display for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for Message {}

impl From<&str> for TransportError {
    fn from(msg: &str) -> Self {
        TransportError::other(Message(msg.to_owned()))
    }
}

impl From<String> for TransportError {
    fn from(msg: String) -> Self {
        TransportError::other(Message(msg))
    }
}

impl From<std::io::Error> for TransportError {
    fn from(e: std::io::Error) -> Self {
        TransportError::other(e)
    }
}

impl From<StreamError> for TransportError {
    fn from(e: StreamError) -> Self {
        TransportError::other(e)
    }
}

impl From<TransportError> for StreamError {
    fn from(e: TransportError) -> Self {
        StreamError::other(e)
    }
}

/// The transport contract — what a log destination implements.
///
/// A transport receives each already-formatted entry through [`log`](Transport::log)
/// and writes it to its backing store. The Logger applies level filtering and
/// formatting upstream, so an entry reaching `log` has passed this transport's
/// level gate and carries both the rendered line (`entry.to_string()`) and the
/// structured record (`entry.info`) — the impl chooses which to persist. A
/// string sink writes `entry.to_string()`; a structured sink reads `entry.info`.
///
/// A transport never touches queueing or threading. The Logger runs one worker
/// task per transport that calls `log` for each entry in order,
/// `flush` on request, and `close` at teardown. A slow `log` backs up the
/// transport's mailbox, which applies its overflow policy.
///
/// There is no sync/async split: a synchronous sink writes
/// `async fn log(...) { sync_work(); Ok(()) }` and its future resolves
/// immediately; a sink doing real I/O `await`s it inside `log`.
///
/// Optionally a transport exposes a streaming query over past entries through
/// [`query_handle`](Transport::query_handle) and an out-of-band ingestion
/// endpoint through [`ingest_handle`](Transport::ingest_handle).
///
/// # Why query and ingest are separate handles
///
/// `log` takes `&mut self` and the `WritableStream` owns the transport for its
/// lifetime, so once the Logger spawns a transport's stream, the transport
/// instance itself is no longer accessible. Query and out-of-band ingest
/// nevertheless have to keep working — query scans past entries from the
/// underlying store; ingest accepts a batch produced elsewhere (e.g., by a
/// periodic proxy from another transport).
///
/// The solution is to *extract* handles from the transport before consuming
/// it. The handles hold whatever stateless config their work needs (a file
/// path, a DB connection string, an HTTP client + URL) and open whatever
/// per-call resources they need (a fresh cursor, a fresh append-mode file
/// handle, a single batched POST). Default both return `None`.
pub trait Transport: Send + Sync + 'static {
    /// Where this transport writes. Selects the default overflow policy:
    /// [`Medium::Local`] blocks the caller when the queue is full,
    /// [`Medium::Remote`] drops the newest entry. Required, so a new transport
    /// states its failure mode instead of inheriting one.
    const MEDIUM: Medium;

    /// Write one formatted entry to the backing store.
    ///
    /// Leaving the returned future unresolved applies backpressure — the stream
    /// won't pull the next entry until it resolves. Returning `Err` surfaces to
    /// the stream as a write error.
    fn log(&mut self, entry: FormattedEntry) -> impl Future<Output = TransportResult<()>> + Send;

    /// Make every entry accepted so far durable. Called when the Logger flushes,
    /// after all earlier `log` calls have returned. A buffering sink drains its
    /// buffer here without closing. Default does nothing.
    fn flush(&mut self) -> impl Future<Output = TransportResult<()>> + Send {
        async { Ok(()) }
    }

    /// Flush and finalize when the Logger tears the transport down.
    ///
    /// Takes `self` by value so a buffering sink can drain its accumulated
    /// state. Called on graceful shutdown only — teardown that must always run
    /// belongs in a `Drop` impl. Default flushes nothing.
    fn close(self) -> impl Future<Output = TransportResult<()>> + Send
    where
        Self: Sized,
    {
        async { Ok(()) }
    }

    fn query_handle(&self) -> Option<Box<dyn DynQueryHandle>> {
        None
    }

    /// Long-lived handle the Logger keeps after the transport's writer half
    /// is consumed by the `WritableStream`. Each `ingest(batch)` call accepts
    /// a `Vec<LogInfo>` and writes it to the transport's underlying store,
    /// independent of the live `log` path the Logger is feeding.
    ///
    /// Used to implement transport-to-transport proxying: drain a source
    /// transport's accumulated logs (via `query_handle`) and feed them into
    /// a target's `ingest_handle`. Default returns `None` for transports
    /// that aren't sensible ingestion targets (stdout/stderr, etc.).
    fn ingest_handle(&self) -> Option<Box<dyn DynIngestHandle>> {
        None
    }
}

/// Adapts any [`Transport`] into a `WritableSink<FormattedEntry>`, for driving a
/// transport through a `WritableStream` directly. The Logger does not use it.
/// Stream errors are terminal, so a failed `log` ends the stream.
pub struct TransportSink<T>(pub T);

impl<T: Transport> WritableSink<FormattedEntry> for TransportSink<T> {
    async fn write(
        &mut self,
        entry: FormattedEntry,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        self.0.log(entry).await.map_err(StreamError::from)
    }

    async fn close(self) -> StreamResult<()> {
        self.0.close().await.map_err(StreamError::from)
    }
}

/// A handle the Logger keeps after the transport itself is consumed by the
/// `WritableStream`. Each call to [`DynQueryHandle::query`] opens a fresh
/// streaming source over the underlying store.
pub trait DynQueryHandle: Send + Sync + 'static {
    fn query(&self, options: &LogQuery) -> Option<Box<dyn DynQuerySource>>;

    /// Synchronous collect for in-memory transports. Returns all matching
    /// entries directly, bypassing `ReadableStream` task/channel overhead.
    /// Network and file transports leave this as `None`; the caller falls
    /// back to the stream path via [`DynQueryHandle::query`].
    fn query_sync(&self, _options: &LogQuery) -> Option<Vec<LogInfo>> {
        None
    }
}

/// Handle for out-of-band batch ingestion into a transport. Holds clonable
/// config (URL+client, file path, DB connection string) and writes each batch
/// to the underlying store independently of the live `log` path.
///
/// Implementations should be safe to call concurrently with the transport's
/// live `write` — typically by opening their own per-call resources rather
/// than sharing mutable state with the live writer.
pub trait DynIngestHandle: Send + Sync + 'static {
    fn ingest<'s>(
        &'s self,
        logs: Vec<LogInfo>,
    ) -> Pin<Box<dyn Future<Output = TransportResult<()>> + Send + 's>>;
}

/// A pull-based query source — the read-side counterpart of [`Transport`].
///
/// A [`DynQueryHandle::query`] returns one of these to stream past entries out
/// of the transport's store. Each [`next`](QuerySource::next) yields the next
/// matching entry, or `Ok(None)` once the results are exhausted. A source never
/// touches the streaming machinery: the Logger wraps it in a
/// [`BoxedQuerySource`] and drives that through a `ReadableStream`, which pulls
/// on demand and applies backpressure via its queuing strategy.
///
/// Synchronous sources return a ready future; sources doing real I/O (a file
/// read, a DB cursor step) `await` it inside `next`.
pub trait QuerySource: Send + 'static {
    fn next(&mut self) -> impl Future<Output = TransportResult<Option<LogInfo>>> + Send;
}

/// Object-safe wrapper for [`QuerySource`].
///
/// `QuerySource::next` uses an `impl Future` return and isn't dyn-compatible.
/// `DynQuerySource` exposes the same shape with a `BoxFuture` return so query
/// handles can return `Box<dyn DynQuerySource>`. A blanket impl converts any
/// `Q: QuerySource` automatically — implementers don't write this themselves.
pub trait DynQuerySource: Send + 'static {
    fn next_dyn(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = TransportResult<Option<LogInfo>>> + Send + '_>>;
}

impl<Q> DynQuerySource for Q
where
    Q: QuerySource,
{
    fn next_dyn(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = TransportResult<Option<LogInfo>>> + Send + '_>> {
        Box::pin(<Q as QuerySource>::next(self))
    }
}

/// Adapts a `Box<dyn DynQuerySource>` into the `ReadableSource<LogInfo>` a
/// `ReadableStream` drives. The query consumer wraps a source in this before
/// building its stream; source authors never construct or see it. This is the
/// single place the stream-source protocol lives on the read side — the mirror
/// of [`TransportSink`] on the write side.
pub struct BoxedQuerySource(pub Box<dyn DynQuerySource>);

impl ReadableSource<LogInfo> for BoxedQuerySource {
    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<LogInfo>,
    ) -> StreamResult<()> {
        match self.0.next_dyn().await.map_err(StreamError::from)? {
            Some(entry) => {
                let _ = controller.enqueue(entry);
            }
            None => {
                let _ = controller.close();
            }
        }
        Ok(())
    }
}
