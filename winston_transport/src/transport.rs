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

/// What a transport receives for each entry. [`FormattedEntry`] carries the
/// rendered line for string sinks; [`LogInfo`] carries the structured record
/// alone, and a route feeding it never renders.
pub trait TransportEntry: Send + 'static {
    /// Whether the route must run its terminal format to produce this entry.
    const RENDERS: bool;

    fn from_formatted(entry: FormattedEntry) -> Self;
}

impl TransportEntry for FormattedEntry {
    const RENDERS: bool = true;

    fn from_formatted(entry: FormattedEntry) -> Self {
        entry
    }
}

impl TransportEntry for LogInfo {
    const RENDERS: bool = false;

    fn from_formatted(entry: FormattedEntry) -> Self {
        entry.info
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
/// `E` is the entry type. The default, [`FormattedEntry`], suits a string sink.
/// A structured sink implements `Transport<LogInfo>` and receives the record
/// without a rendered line, so the route skips rendering for it.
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
/// Optionally a transport also implements [`Queryable`] to expose a streaming
/// query over past entries, and [`Ingestible`] to accept out-of-band batches.
pub trait Transport<E = FormattedEntry>: Send + Sync + 'static {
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
    fn log(&mut self, entry: E) -> impl Future<Output = TransportResult<()>> + Send;

    /// Write several entries that were already waiting when the worker woke.
    /// A transport with a bulk path (a database `insert_many`, one HTTP
    /// request) overrides this. The default calls [`log`](Transport::log) for
    /// each entry, keeps going after a failure and returns the first error, so
    /// one bad entry does not discard the rest.
    fn log_batch(&mut self, entries: Vec<E>) -> impl Future<Output = TransportResult<()>> + Send
    where
        E: Send,
    {
        async move {
            let mut first_error = None;
            for entry in entries {
                if let Err(err) = self.log(entry).await {
                    first_error.get_or_insert(err);
                }
            }
            first_error.map_or(Ok(()), Err)
        }
    }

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
}

/// A transport whose past entries can be read back. Querying is a capability
/// of the store, not of the write path, so it is a separate trait: a
/// transport that keeps no history (a terminal, a write-only service) does not
/// implement it, and registering one as queryable is a compile error.
///
/// The Logger consumes the transport into its worker when it admits it, so the
/// handle is extracted first and outlives the transport. The handle holds the
/// stateless config its reads need (a file path, a connection string) and opens
/// its own resources per call.
pub trait Queryable {
    fn query_handle(&self) -> Box<dyn DynQueryHandle>;
}

/// A transport that accepts batches produced elsewhere, such as the output of
/// another transport's query. The handle writes independently of the live
/// `log` path. See [`proxy`](crate::proxy) for the copy and drain helpers.
pub trait Ingestible {
    fn ingest_handle(&self) -> Box<dyn DynIngestHandle>;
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
