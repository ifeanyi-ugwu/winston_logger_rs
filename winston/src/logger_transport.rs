use std::{fmt, sync::Arc};

use logform::FormattedEntry;
use logform::{FormatPipeline, IntoFormatPipeline};
use parking_lot::Mutex;
use winston_transport::{DynQueryHandle, Medium, Queryable, Transport, TransportEntry};

use crate::{
    logger_options::OverflowPolicy,
    pipeline::{ErrorHook, TransportOp},
    queued::{make_worker_builder, TransportWorkerBuilder, DEFAULT_TRANSPORT_QUEUE_CAPACITY},
    sink::Sink,
};

/// How a route delivers entries: through a queue and a worker that owns a
/// [`Transport`], or straight into a sink on the caller's thread.
pub(crate) enum Backend {
    Worker(TransportWorkerBuilder),
    Direct(Arc<dyn Sink<FormattedEntry>>),
}

/// Configuration the Logger holds about a registered transport.
///
/// The write side of a transport is consumed when the Logger admits it — the
/// typed transport moves into its worker task. The read side (`query_handle`)
/// is extracted before consumption and stored separately so `Logger::query`
/// keeps working independently of the worker's lifetime.
#[derive(Clone)]
pub struct LoggerTransport {
    /// One-shot. The Logger takes this when admitting the transport;
    /// subsequent reads see `None`.
    backend: Arc<Mutex<Option<Backend>>>,
    /// Long-lived. Open as many query streams as you like, even after the
    /// worker has taken the transport.
    query_handle: Option<Arc<dyn DynQueryHandle>>,
    level: Option<String>,
    format: Option<Arc<FormatPipeline>>,
    overflow_policy: OverflowPolicy,
    queue_capacity: usize,
    on_error: Option<ErrorHook>,
    renders: bool,
}

impl LoggerTransport {
    /// Wraps `transport` so that its level, format, queue and error hook can be set
    /// before it is attached.
    ///
    /// Unless changed, it follows the logger's level and format, takes its overflow
    /// policy from [`Transport::MEDIUM`] (`Local` blocks, `Remote` drops the newest),
    /// queues up to [`DEFAULT_TRANSPORT_QUEUE_CAPACITY`] entries and reports failures
    /// on stderr. It is not queryable, even if the transport implements
    /// [`Queryable`]; use [`queryable`](LoggerTransport::queryable) for that.
    ///
    /// No worker starts until a logger attaches it. It can be attached once, clones
    /// included. One that is never attached drops the transport without calling its
    /// `close`.
    ///
    /// `E` is inferred unless the transport implements `Transport` for both entry
    /// types. [`structured`](LoggerTransport::structured) picks
    /// [`LogInfo`](logform::LogInfo).
    pub fn new<E, T>(transport: T) -> Self
    where
        E: TransportEntry,
        T: Transport<E>,
    {
        Self {
            renders: E::RENDERS,
            backend: Arc::new(Mutex::new(Some(Backend::Worker(
                make_worker_builder::<E, T>(transport),
            )))),
            query_handle: None,
            level: None,
            format: None,
            overflow_policy: match <T as Transport<E>>::MEDIUM {
                Medium::Local => OverflowPolicy::Block,
                Medium::Remote => OverflowPolicy::DropNewest,
            },
            queue_capacity: DEFAULT_TRANSPORT_QUEUE_CAPACITY,
            on_error: None,
        }
    }

    /// Register a transport that takes the structured [`LogInfo`](logform::LogInfo)
    /// record. The route never renders a line for it, so a structured store pays
    /// nothing for the format's terminal step.
    pub fn structured<T>(transport: T) -> Self
    where
        T: Transport<logform::LogInfo>,
    {
        Self::new::<logform::LogInfo, T>(transport)
    }

    /// Deliver to `sink` on the calling thread, with no queue and no worker.
    /// The entry is written before `log` returns, so it survives a crash that
    /// follows, and a slow sink slows the caller. Use it for a terminal. The
    /// overflow policy and queue capacity do not apply, and `on_error` is not
    /// called: a failed write is counted in `failed_total`. A panic in `flush`
    /// or `close` is caught when a [`Logger`](crate::Logger) flushes or closes
    /// the sink.
    ///
    /// Closing the transport closes `sink`, also for any other logger that
    /// shares it.
    pub fn from_sink(sink: impl Sink<FormattedEntry> + 'static) -> Self {
        let mut this = Self::new::<FormattedEntry, _>(NoTransport);
        this.backend = Arc::new(Mutex::new(Some(Backend::Direct(Arc::new(sink)))));
        this
    }

    /// Register a transport whose history `Logger::query` can read. The read
    /// handle is taken before the transport moves into its worker.
    ///
    /// A transport without a read side does not implement [`Queryable`], so
    /// registering one as queryable does not compile:
    ///
    /// ```compile_fail
    /// use winston::{transports::stdout, LoggerTransport};
    /// let _ = LoggerTransport::queryable(stdout());
    /// ```
    pub fn queryable<E, T>(transport: T) -> Self
    where
        E: TransportEntry,
        T: Transport<E> + Queryable,
    {
        let query_handle: Arc<dyn DynQueryHandle> = Arc::from(transport.query_handle());
        let mut this = Self::new::<E, T>(transport);
        this.query_handle = Some(query_handle);
        this
    }

    /// The least severe level this transport takes, in place of the logger's. A
    /// name the logger's level table lacks is reported on stderr, and the
    /// transport then follows the logger.
    pub fn with_level(mut self, level: impl Into<String>) -> Self {
        self.level = Some(level.into());
        self
    }

    /// A format for this transport, in place of the logger's rendering.
    ///
    /// The logger's transforms still run first, once per entry, and `format` receives
    /// their result. Only the logger's rendering step is replaced. A logger format
    /// such as `timestamp().chain(json())` is a rendering step as a whole, so this
    /// transport gets none of its enrichment; `timestamp().finalize(json())` keeps the
    /// two apart.
    ///
    /// A format with no rendering step, made with
    /// [`into_pipeline`](logform::FinalizeExt::into_pipeline), does not fall back to
    /// the logger's: a string transport then writes the `Display` form of
    /// [`LogInfo`](logform::LogInfo). An entry that `format` drops is missed by this
    /// transport only. A structured transport runs the transforms and never renders.
    pub fn with_format<F>(mut self, format: F) -> Self
    where
        F: IntoFormatPipeline,
    {
        self.format = Some(Arc::new(format.into_format_pipeline()));
        self
    }

    /// What happens when this transport's queue is full, in place of the default from
    /// its [`MEDIUM`](Transport::MEDIUM). It does not apply to a
    /// [`from_sink`](LoggerTransport::from_sink) transport, which has no queue. A
    /// transport that is already attached keeps the policy it was attached with.
    pub fn with_overflow_policy(mut self, policy: OverflowPolicy) -> Self {
        self.overflow_policy = policy;
        self
    }

    /// Set the per-transport **mailbox** capacity — the buffer the caller
    /// dispatches into, which bears the slot's [`OverflowPolicy`]. This is the
    /// burst-absorption depth: a `Block` slot parks the caller, and a `Drop`
    /// slot starts dropping, once this many entries are queued. The worker
    /// also holds what it is writing: one entry, or a batch of up to 64 for a
    /// transport that sets [`BATCHED`](Transport::BATCHED).
    ///
    /// Clamped to a minimum of 1. Defaults to
    /// [`DEFAULT_TRANSPORT_QUEUE_CAPACITY`].
    pub fn with_queue_capacity(mut self, capacity: usize) -> Self {
        self.queue_capacity = capacity.max(1);
        self
    }

    /// Replace the default failure report (rate-limited stderr) with `hook`,
    /// called once per failed `log`, `log_batch`, `flush` or `close` call on this
    /// transport. The failure is still counted in `failed_total`. The hook runs on the
    /// transport's worker and must not log through the logger.
    pub fn on_error<F>(mut self, hook: F) -> Self
    where
        F: Fn(TransportOp, &winston_transport::TransportError) + Send + Sync + 'static,
    {
        self.on_error = Some(Arc::new(hook));
        self
    }

    pub(crate) fn renders(&self) -> bool {
        self.renders
    }

    pub(crate) fn error_hook(&self) -> Option<&ErrorHook> {
        self.on_error.as_ref()
    }

    /// The level set with [`with_level`](LoggerTransport::with_level), or `None` if
    /// the transport follows the logger. The name is not checked against a level
    /// table.
    pub fn get_level(&self) -> Option<&String> {
        self.level.as_ref()
    }

    /// This transport's own format, or `None` if it uses the logger's.
    pub fn get_format(&self) -> Option<Arc<FormatPipeline>> {
        self.format.clone()
    }

    /// The policy set, or the default from the transport's
    /// [`MEDIUM`](Transport::MEDIUM). Unused by a
    /// [`from_sink`](LoggerTransport::from_sink) transport, which reports `Block`
    /// unless another was set.
    pub fn overflow_policy(&self) -> OverflowPolicy {
        self.overflow_policy
    }

    /// The queue's capacity in entries, at least 1. Unused by a
    /// [`from_sink`](LoggerTransport::from_sink) transport.
    pub fn queue_capacity(&self) -> usize {
        self.queue_capacity
    }

    /// The read side that `Logger::query` uses. `None` unless this was made with
    /// [`queryable`](LoggerTransport::queryable). It stays usable after the transport
    /// has moved into its worker.
    pub fn query_handle(&self) -> Option<&Arc<dyn DynQueryHandle>> {
        self.query_handle.as_ref()
    }

    /// Whether `other` is this transport or a clone of it, whatever their settings.
    pub(crate) fn is_clone_of(&self, other: &LoggerTransport) -> bool {
        Arc::ptr_eq(&self.backend, &other.backend)
    }

    /// Take the one-shot writer builder. Returns `None` if already consumed.
    /// Only slot admission calls this.
    pub(crate) fn take_backend(&self) -> Option<Backend> {
        self.backend.lock().take()
    }
}

impl fmt::Debug for LoggerTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoggerTransport")
            .field("level", &self.level)
            .field("format", &self.format.as_ref().map(|_| "Format<...>"))
            .field("queryable", &self.query_handle.is_some())
            .field("overflow_policy", &self.overflow_policy)
            .field("queue_capacity", &self.queue_capacity)
            .finish()
    }
}

/// What [`Logger::add_transport`](crate::Logger::add_transport),
/// [`LoggerOptions::transport`](crate::LoggerOptions::transport) and the logger
/// builder accept: a [`LoggerTransport`], or any [`Transport`] that takes
/// [`FormattedEntry`].
///
/// A transport that takes only [`LogInfo`](logform::LogInfo) does not implement
/// it; wrap one with [`LoggerTransport::structured`]. Implement it yourself for a
/// type that is not a transport, such as a configuration struct that builds one.
pub trait IntoLoggerTransport {
    /// A bare transport gets the defaults of [`LoggerTransport::new`]; a
    /// [`LoggerTransport`] is returned unchanged.
    fn into_logger_transport(self) -> LoggerTransport;
}

impl<T> IntoLoggerTransport for T
where
    T: Transport,
{
    fn into_logger_transport(self) -> LoggerTransport {
        LoggerTransport::new(self)
    }
}

impl IntoLoggerTransport for LoggerTransport {
    fn into_logger_transport(self) -> LoggerTransport {
        self
    }
}

/// Placeholder that lets a direct route reuse `LoggerTransport::new`'s defaults.
/// Never spawned: `from_sink` replaces its backend.
struct NoTransport;

impl Transport for NoTransport {
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, _: FormattedEntry) -> winston_transport::TransportResult<()> {
        Ok(())
    }
}
