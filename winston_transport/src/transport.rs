use std::{any::Any, error::Error, fmt, future::Future, pin::Pin, sync::Arc, time::Duration};

use logform::{FormattedEntry, LogInfo};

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
///
/// An error is transient unless it is built with
/// [`permanent`](TransportError::permanent). A transient one can carry how long the
/// destination asked to be left alone, set with
/// [`with_retry_after`](TransportError::with_retry_after). An error hook can reach the
/// wrapped error with [`downcast_ref`](TransportError::downcast_ref).
#[derive(Debug, Clone)]
pub struct TransportError {
    source: Arc<dyn Error + Send + Sync + 'static>,
    permanent: bool,
    retry_after: Option<Duration>,
}

impl TransportError {
    /// Wrap any error type as a transient failure, one that repeating the call
    /// may clear. A `TransportError` is returned as it is, permanent or not.
    pub fn other<E>(e: E) -> Self
    where
        E: Error + Send + Sync + 'static,
    {
        if let Some(already) = (&e as &dyn Any).downcast_ref::<TransportError>() {
            return already.clone();
        }
        TransportError {
            source: Arc::new(e),
            permanent: false,
            retry_after: None,
        }
    }

    /// Wrap a failure that repeating the same call cannot clear, such as a
    /// rejected payload or bad credentials. [`Retry`](crate::Retry) returns it
    /// without another attempt. A `TransportError` keeps the error it wraps and
    /// becomes permanent.
    pub fn permanent<E>(e: E) -> Self
    where
        E: Error + Send + Sync + 'static,
    {
        TransportError {
            permanent: true,
            ..Self::other(e)
        }
    }

    /// Whether the error was built with [`permanent`](TransportError::permanent),
    /// also after rewrapping with [`other`](TransportError::other).
    /// [`Retry`](crate::Retry) does not repeat such a call. The Logger treats both
    /// kinds alike.
    pub fn is_permanent(&self) -> bool {
        self.permanent
    }

    /// Ask for the call not to be repeated until `delay` has passed, for a
    /// destination that says how long to wait. [`Retry`](crate::Retry) honours it
    /// on a transient error.
    pub fn with_retry_after(mut self, delay: Duration) -> Self {
        self.retry_after = Some(delay);
        self
    }

    /// The delay set with [`with_retry_after`](TransportError::with_retry_after).
    pub fn retry_after(&self) -> Option<Duration> {
        self.retry_after
    }

    /// The wrapped error, if it is an `E`.
    pub fn downcast_ref<E>(&self) -> Option<&E>
    where
        E: Error + 'static,
    {
        self.source.downcast_ref()
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&*self.source, f)
    }
}

impl Error for TransportError {
    /// The wrapped error itself. `Display` prints the same error, so a printer
    /// that walks the chain shows its message twice.
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&*self.source)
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

/// What a transport receives for each entry. [`FormattedEntry`] carries the
/// rendered line for string sinks; [`LogInfo`] carries the structured record
/// alone, and a route feeding it never renders.
pub trait TransportEntry: Send + 'static {
    /// Whether the route must run its terminal format to produce this entry.
    const RENDERS: bool;

    /// Build the value handed to the transport. The Logger's worker calls this for
    /// each entry, before the `log` or `log_batch` that takes it. `FormattedEntry`
    /// is passed whole, and `LogInfo` keeps `entry.info` alone.
    ///
    /// `entry.rendered` can be `None` even when [`RENDERS`](TransportEntry::RENDERS)
    /// is `true`, such as when no format is set. An implementation with `RENDERS`
    /// set to `false` should not read it.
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
/// A transport receives each entry through [`log`](Transport::log) and writes it
/// to its backing store. The Logger applies level filtering and formatting
/// upstream, so an entry reaching `log` has passed this transport's level gate.
/// With the default entry type it carries both the rendered line
/// (`entry.to_string()`) and the structured record (`entry.info`), and the impl
/// chooses which to persist.
///
/// `E` is the entry type. The default, [`FormattedEntry`], suits a string sink.
/// A structured sink implements `Transport<LogInfo>` and receives the record
/// without a rendered line, so the route skips rendering for it.
///
/// A transport never touches queueing or threading. The Logger runs one worker
/// task per transport that passes it the entries in order through `log`, or
/// through [`log_batch`](Transport::log_batch) for entries waiting together when
/// [`BATCHED`](Transport::BATCHED) is `true`. The worker calls `flush` on request
/// and `close` at teardown. A slow write backs up the transport's mailbox, which
/// applies its overflow policy.
///
/// # Errors
///
/// An `Err` from `log`, `log_batch` or `flush` means that nothing from that call
/// was delivered and that the transport kept no part of it. Repeating the call
/// with the same input is then safe: it neither loses nor duplicates an entry, as
/// far as the backend can tell. [`Retry`](crate::Retry) relies on this.
///
/// A transport cannot tell a lost acknowledgement from a failed write. When a
/// request times out after the destination stored it, repeating the call writes
/// the entry twice, unless the destination deduplicates.
///
/// There are two exceptions:
///
/// - `log_batch` on a transport that leaves [`BATCHED`](Transport::BATCHED)
///   `false`. The default writes entry by entry, so its `Err` leaves the entries
///   before the failed one delivered, also through `Retry`. The Logger calls
///   `log_batch` only when `BATCHED` is `true`, so only code that calls it
///   directly sees this.
/// - A transport may deliver the entries it can and return a
///   [permanent](TransportError::permanent) error that names the rejected ones,
///   such as `RejectedEntries` in `winston_mongodb`. The transport documents this,
///   and whether repeating the call would write the delivered entries again.
///   `Retry` never repeats a permanent error, so it adds no duplicates.
///
/// An implementation also follows these rules:
///
/// - Do not collect entries for a later send across `log` calls. Their `log` has
///   already returned `Ok`, so when that send fails no caller can repeat them.
///   Batching belongs to the queue, through [`BATCHED`](Transport::BATCHED) and
///   [`log_batch`](Transport::log_batch). A `BufWriter` or a driver's socket
///   buffer is fine, and `flush` empties it.
/// - When the destination says how long to wait, attach it to a transient error with
///   [`TransportError::with_retry_after`].
/// - Return [`TransportError::permanent`] for a failure that repeating the call
///   cannot clear, such as a rejected payload or bad credentials.
/// - Optional setup, such as creating an index, must not fail a write.
///
/// There is no sync/async split: a synchronous sink writes
/// `async fn log(...) { sync_work(); Ok(()) }` and its future resolves
/// immediately; a sink doing real I/O `await`s it inside `log`.
///
/// Optionally a transport also implements [`Queryable`] to expose a streaming
/// query over past entries, and [`Ingestible`] to accept out-of-band batches.
pub trait Transport<E = FormattedEntry>: Send + 'static {
    /// Where this transport writes. Selects the default overflow policy:
    /// [`Medium::Local`] blocks the caller when the queue is full,
    /// [`Medium::Remote`] drops the newest entry. Required, so a new transport
    /// states its failure mode instead of inheriting one.
    const MEDIUM: Medium;

    /// Write one formatted entry to the backing store.
    ///
    /// The worker takes no further entry from the queue until the returned future
    /// resolves, so a slow write applies backpressure. The Logger counts an `Err`,
    /// passes it to the error hook and goes on to the next entry. See the
    /// [error contract](Transport#errors).
    fn log(&mut self, entry: E) -> impl Future<Output = TransportResult<()>> + Send;

    /// Whether the worker hands this transport queued entries in batches
    /// through [`log_batch`](Transport::log_batch). Set it to `true` only with a
    /// `log_batch` that has a bulk path. A transport that leaves it `false` gets
    /// one `log` call per entry, so each failure is reported on its own, and an
    /// overridden `log_batch` is never called.
    const BATCHED: bool = false;

    /// Write several entries that were already waiting when the worker woke. An
    /// entry waiting alone goes to [`log`](Transport::log).
    /// A transport with a bulk path (a database `insert_many`, one HTTP
    /// request) overrides this and must also set
    /// [`BATCHED`](Transport::BATCHED) to `true`: nothing checks that the two
    /// agree, and without it the Logger never calls the override. An error from a
    /// batch is reported once, whatever the number of entries it covered.
    ///
    /// An override is all or nothing under the [error contract](Transport#errors):
    /// `Err` means that no entry of the batch was delivered, unless it is a
    /// permanent error that names the rejected entries. A backend that can
    /// store part of a batch needs a stable key per entry, so that repeating the
    /// batch skips the entries it already holds.
    ///
    /// The default calls [`log`](Transport::log) for each entry and returns the
    /// first error without writing the entries after it. The entries before it
    /// stay delivered, so repeating the batch writes them again.
    fn log_batch(&mut self, entries: Vec<E>) -> impl Future<Output = TransportResult<()>> + Send
    where
        E: Send,
    {
        async move {
            for entry in entries {
                self.log(entry).await?;
            }
            Ok(())
        }
    }

    /// Empty the write buffers under the transport, such as a `BufWriter` or a
    /// driver's socket buffer. Called when the Logger flushes, after all earlier
    /// `log` calls have returned. Default does nothing.
    fn flush(&mut self) -> impl Future<Output = TransportResult<()>> + Send {
        async { Ok(()) }
    }

    /// Flush and finalize when the Logger tears the transport down.
    ///
    /// Takes `self` by value so the transport can consume its state to write a
    /// trailer or shut a connection down. Called on graceful shutdown only —
    /// teardown that must always run belongs in a `Drop` impl. The default calls
    /// [`flush`](Transport::flush); an override flushes for itself.
    fn close(mut self) -> impl Future<Output = TransportResult<()>> + Send
    where
        Self: Sized,
    {
        async move { self.flush().await }
    }
}

/// A transport whose past entries can be read back. Querying is a capability
/// of the store, not of the write path, so it is a separate trait: a
/// transport that keeps no history (a terminal, a write-only service) does not
/// implement it, and registering one as queryable is a compile error.
///
/// The Logger consumes the transport into its worker when it admits it, so the
/// handle is extracted first and outlives the transport. The handle holds what
/// its reads need, such as a file path or a database client it shares with the
/// transport.
///
/// `Logger::query` reads only the transports registered as queryable, with
/// `LoggerTransport::queryable` or the builder's `queryable_transport`. A plain
/// registration of a `Queryable` transport is not queried.
pub trait Queryable {
    /// Make the handle that reads this transport's store.
    ///
    /// `LoggerTransport::queryable` calls it once, before the transport moves into its
    /// worker, so no connection that the first `log` opens exists yet. It cannot fail:
    /// report a store that will not open from [`DynQueryHandle::query`] or from the
    /// source's first `next`. [`Retry`](crate::Retry) returns the wrapped
    /// transport's handle, so queries are not retried.
    fn query_handle(&self) -> Box<dyn DynQueryHandle>;
}

/// A transport that accepts batches produced elsewhere, such as the output of
/// another transport's query. A batch does not pass through the transport's
/// queue. See [`proxy`](crate::proxy) for the copy and drain helpers.
pub trait Ingestible {
    /// Make the handle that writes batches to this transport's store.
    ///
    /// Take it before registering the transport, which the Logger then owns. A batch
    /// written through it skips the Logger's level filtering, formatting and overflow
    /// policy along with the queue. [`Retry`](crate::Retry) returns the wrapped
    /// transport's handle, so a failed `ingest` is not retried.
    fn ingest_handle(&self) -> Box<dyn DynIngestHandle>;
}

/// A handle the Logger keeps after the transport itself has moved into its
/// worker. Each call to [`DynQueryHandle::query`] opens a fresh
/// streaming source over the underlying store, or fails if the store cannot be
/// opened. A source that connects lazily reports that from its first `next`.
pub trait DynQueryHandle: Send + Sync + 'static {
    /// Open a new source, independent of earlier ones, over the entries that
    /// `options` selects.
    ///
    /// The implementation applies all of `options`: the time window,
    /// [`predicate`](LogQuery::predicate) (which covers levels, search term and filter
    /// only), order, start, limit and fields. The Logger filters nothing afterwards.
    /// The source is `'static`, so it takes copies of what it needs from `options`.
    ///
    /// The call is synchronous and runs on the caller's thread or task, so leave I/O
    /// that has to be awaited to the source's `next`. The Logger does not flush before
    /// a query, so entries still queued for the transport can be missing. It tries
    /// [`query_sync`](DynQueryHandle::query_sync) first and does not call `query` when
    /// that returns `Some`.
    ///
    /// # Errors
    ///
    /// The store could not be opened.
    fn query(&self, options: &LogQuery) -> TransportResult<Box<dyn DynQuerySource>>;

    /// Synchronous collect for in-memory transports. Returns all matching
    /// entries directly, without a source to pull from. Network and file
    /// transports leave this as `None`; the caller falls back to
    /// [`DynQueryHandle::query`].
    fn query_sync(&self, _options: &LogQuery) -> Option<Vec<LogInfo>> {
        None
    }
}

/// Handle for out-of-band batch ingestion into a transport. Writes each batch to
/// the underlying store without passing through the transport's queue.
///
/// Implementations should be safe to call concurrently with the transport's
/// live `log`. A handle can share a client with the transport, or take the lock
/// of a writer they share.
pub trait DynIngestHandle: Send + Sync + 'static {
    /// Write `logs` to the store.
    ///
    /// `Ok` means that the store acknowledged every entry. A caller may delete its
    /// own copy on the strength of it, so an implementation does not return `Ok`
    /// for entries it still holds or has skipped.
    ///
    /// `Err` is weaker than in [`Transport`]: none, some or all of the entries may
    /// have been written, and the error does not say which. The caller keeps its
    /// copy and repeats the whole batch, or gives up. The handle keeps nothing
    /// from a failed call and stays usable. Delivery is therefore at least once,
    /// and a repeated batch leaves duplicates unless the store deduplicates on a
    /// key such as [`content_id`](crate::content_id).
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
/// touches a streaming library: the Logger pulls it directly, and `winston_streams`
/// adapts it to a `ReadableStream`.
///
/// Synchronous sources return a ready future; sources doing real I/O (a file
/// read, a DB cursor step) `await` it inside `next`.
pub trait QuerySource: Send + 'static {
    /// The next matching entry, or `Ok(None)` once there are no more.
    ///
    /// # Errors
    ///
    /// Stop at the first `Err`. A later call may return `Ok(None)` although entries
    /// were left unread, so a caller that carries on and then deletes the store loses
    /// them. The Logger and the [`proxy`](crate::proxy) helpers stop there, and the
    /// Logger discards what it had read from that transport.
    fn next(&mut self) -> impl Future<Output = TransportResult<Option<LogInfo>>> + Send;
}

/// Object-safe wrapper for [`QuerySource`].
///
/// `QuerySource::next` uses an `impl Future` return and isn't dyn-compatible.
/// `DynQuerySource` exposes the same shape with a `BoxFuture` return so query
/// handles can return `Box<dyn DynQuerySource>`. A blanket impl converts any
/// `Q: QuerySource` automatically — implementers don't write this themselves.
pub trait DynQuerySource: Send + 'static {
    /// [`QuerySource::next`] for a `Box<dyn DynQuerySource>`, with the same results
    /// and the same rule about errors. It boxes a future per call, so call `next` when
    /// the concrete type is known.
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, io};

    /// `Cell` is `Send` and not `Sync`, so this compiles only while the trait
    /// asks for `Send` alone.
    struct Unshareable(Cell<usize>);

    impl Transport for Unshareable {
        const MEDIUM: Medium = Medium::Local;

        async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
            self.0.set(self.0.get() + 1);
            Ok(())
        }
    }

    #[test]
    fn a_transport_may_hold_state_that_is_not_sync() {
        let mut transport = Unshareable(Cell::new(0));
        let entry = FormattedEntry::new(LogInfo::new("info", "x"), None);
        futures::executor::block_on(transport.log(entry)).unwrap();
        assert_eq!(transport.0.get(), 1);
    }

    /// Fails to write `b` and fails every flush.
    #[derive(Default)]
    struct Defaults {
        written: Vec<String>,
    }

    impl Transport for Defaults {
        const MEDIUM: Medium = Medium::Local;

        async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
            if entry.info.message == "b" {
                return Err("rejected".into());
            }
            self.written.push(entry.info.message);
            Ok(())
        }

        async fn flush(&mut self) -> TransportResult<()> {
            Err("flush failed".into())
        }
    }

    #[test]
    fn the_default_batch_stops_at_the_first_failure() {
        let mut transport = Defaults::default();
        let batch = ["a", "b", "c"]
            .map(|m| FormattedEntry::new(LogInfo::new("info", m), None))
            .into();
        let err = futures::executor::block_on(transport.log_batch(batch)).unwrap_err();
        assert_eq!(err.to_string(), "rejected");
        assert_eq!(transport.written, ["a"]);
    }

    #[test]
    fn the_default_close_flushes_and_reports_its_error() {
        let err = futures::executor::block_on(Defaults::default().close()).unwrap_err();
        assert_eq!(err.to_string(), "flush failed");
    }

    #[test]
    fn an_error_exposes_the_error_it_wraps() {
        let err = TransportError::from(io::Error::from(io::ErrorKind::TimedOut));

        let direct = err.downcast_ref::<io::Error>().map(io::Error::kind);
        let through_source = err
            .source()
            .and_then(|e| e.downcast_ref::<io::Error>())
            .map(io::Error::kind);

        assert_eq!(direct, Some(io::ErrorKind::TimedOut));
        assert_eq!(through_source, Some(io::ErrorKind::TimedOut));
        assert!(err.downcast_ref::<fmt::Error>().is_none());
    }

    #[test]
    fn wrapping_a_transport_error_again_keeps_its_kind_and_cause() {
        let rejected = TransportError::permanent(io::Error::from(io::ErrorKind::InvalidData));
        let wrapped = TransportError::other(rejected);
        assert!(wrapped.is_permanent());
        assert!(wrapped.downcast_ref::<io::Error>().is_some());

        let made_permanent = TransportError::permanent(TransportError::other(fmt::Error));
        assert!(made_permanent.is_permanent());
        assert!(made_permanent.downcast_ref::<fmt::Error>().is_some());
    }

    #[test]
    fn only_an_error_built_as_permanent_is_permanent() {
        assert!(TransportError::permanent(fmt::Error).clone().is_permanent());
        assert!(!TransportError::other(fmt::Error).is_permanent());
        assert!(!TransportError::from("down").is_permanent());
    }

    #[test]
    fn rewrapping_an_error_keeps_its_delay() {
        let delay = Duration::from_secs(7);
        let err = TransportError::from("down").with_retry_after(delay);
        assert_eq!(
            TransportError::other(err.clone()).retry_after(),
            Some(delay)
        );
        assert_eq!(TransportError::permanent(err).retry_after(), Some(delay));
    }
}
