use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    io::Write as _,
    panic::AssertUnwindSafe,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, RwLock,
    },
};

use futures::channel::mpsc as fmpsc;
use futures::future::BoxFuture;
use futures::{FutureExt, StreamExt};
use logform::{FormatPipeline, FormattedEntry, LogInfo};
use winston_transport::{DynQueryHandle, TransportError};

use crate::{
    completion::{self, Completion, Reporter},
    delivery::{is_delivering, mark_close},
    logger::TransportHandle,
    logger_levels::LoggerLevels,
    logger_transport::Backend,
    logger_transport::LoggerTransport,
    queued::{Queued, WatchedQueue},
    sink::{Fanout, Offer, Pending, Settled, Sink},
};

#[cfg(feature = "async-log")]
use crate::queued::CancelGuard;

/// Snapshot of a transport's lifetime counters.
///
/// Returned by [`Logger::transport_stats`](crate::Logger::transport_stats).
/// All fields are monotonically non-decreasing. Queue depth is not exposed;
/// derive throughput / drop rate by sampling.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransportStats {
    /// Entries successfully handed to the transport's mailbox, or accepted by a
    /// direct sink. Under [`DropOldest`](crate::OverflowPolicy::DropOldest) this
    /// includes entries evicted later, which `dropped_total` also counts.
    pub dispatched_total: u64,
    /// Entries dropped at the mailbox boundary because the mailbox was
    /// full and the slot's [`OverflowPolicy`](crate::OverflowPolicy) selected a
    /// drop variant, or because a blocking dispatch found it full on a thread
    /// that [is delivering](crate::is_delivering) another entry and so cannot
    /// wait.
    pub dropped_total: u64,
    /// Entries lost when a `log_async` future was cancelled while this slot
    /// was backpressured — the awaiting `send` dropped before it enqueued.
    /// Distinct from `dropped_total` (policy drops); always 0 for sync `log`
    /// and when the `async-log` feature is off.
    pub cancelled_total: u64,
    /// Entries that reached the transport and were lost because the write
    /// failed. A failed batch counts every entry in it. A failed `flush` or
    /// `close` adds one, because the transport does not report how many entries
    /// it affected. Failed entries are not retried, and the transport keeps
    /// receiving later ones. For a direct sink, the entries it dropped when
    /// [offered](crate::Offer::Dropped) or [waited on](crate::Settled::Dropped);
    /// its failed flushes are not counted.
    pub failed_total: u64,
}

/// The transport call that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportOp {
    /// A `log` or `log_batch` call. The entries in it are not retried.
    Log,
    /// A `flush` call. [`Logger::flush`](crate::Logger::flush) does not return
    /// this failure.
    Flush,
    /// The `close` call, which is the last call the transport receives.
    Close,
}

impl TransportOp {
    fn as_str(self) -> &'static str {
        match self {
            TransportOp::Log => "log",
            TransportOp::Flush => "flush",
            TransportOp::Close => "close",
        }
    }
}

/// Receives every failed transport call, on the transport's worker, once per
/// call: a failed batch is one report. It runs
/// outside the logger, so it must not log through the logger it observes: each
/// failure would log an entry that fails in turn.
pub type ErrorHook = Arc<dyn Fn(TransportOp, &TransportError) + Send + Sync>;

#[derive(Default)]
pub(crate) struct TransportStatsInner {
    pub(crate) on_error: std::sync::OnceLock<ErrorHook>,
    pub(crate) dispatched_total: AtomicU64,
    pub(crate) dropped_total: AtomicU64,
    pub(crate) cancelled_total: AtomicU64,
    pub(crate) failed_total: AtomicU64,
}

impl TransportStatsInner {
    /// `lost` is how much the failure adds to `failed_total`.
    pub(crate) fn record_failure(&self, op: TransportOp, lost: usize, err: &TransportError) {
        let lost = lost as u64;
        let before = self.failed_total.fetch_add(lost, Ordering::Relaxed);
        let n = before + lost;
        if let Some(hook) = self.on_error.get() {
            hook(op, err);
            return;
        }
        let op = op.as_str();
        // First failure, then once per 1000, so a dead sink does not flood stderr.
        if before == 0 || before / 1000 != n / 1000 {
            report(format_args!(
                "[winston] transport {op} failed (failed_total: {n}): {err}"
            ));
        }
    }

    pub(crate) fn snapshot(&self) -> TransportStats {
        TransportStats {
            dispatched_total: self.dispatched_total.load(Ordering::Relaxed),
            dropped_total: self.dropped_total.load(Ordering::Relaxed),
            cancelled_total: self.cancelled_total.load(Ordering::Relaxed),
            failed_total: self.failed_total.load(Ordering::Relaxed),
        }
    }
}

/// Shared map between the Logger (read-only consumer) and route admission
/// (which inserts on admit, removes on tear-down). Cheap reads via
/// `Arc::clone` on the inner — counter loads happen against the cloned
/// `TransportStatsInner` without holding the map lock.
pub(crate) type TransportStatsMap = Arc<RwLock<HashMap<TransportHandle, Arc<TransportStatsInner>>>>;

/// Edge-triggered notification of per-transport backpressure transitions.
///
/// Subscribe via [`Logger::subscribe_backpressure`](crate::Logger::subscribe_backpressure).
/// A mailbox is checked when an entry is offered to it, and an event marks a
/// change in what entries find: a run of entries that all find it full produces
/// one `Saturated`. A mailbox that stays near capacity can still alternate once
/// for every entry the worker takes. A sink added with
/// [`from_sink`](crate::LoggerTransport::from_sink) emits nothing, even one that
/// queues entries itself. Pair with [`TransportStats`] for steady-state numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BackpressureEvent {
    /// An entry found the slot's mailbox full. The slot's
    /// [`OverflowPolicy`](crate::OverflowPolicy) applies to it and to every later
    /// entry that finds the mailbox full.
    Saturated {
        /// The transport whose queue this is, for
        /// [`Logger::transport_stats`](crate::Logger::transport_stats) or
        /// [`Logger::remove_transport`](crate::Logger::remove_transport).
        /// Construction returns no handle for the transports it is given, and
        /// this field is one way to learn theirs.
        handle: TransportHandle,
    },
    /// An entry found room after `Saturated`. Draining alone does not emit this,
    /// so a mailbox that empties while nothing is logged is reported at the next
    /// entry. An entry that a `Block` slot waited to enqueue does not emit it
    /// either.
    Recovered {
        /// The transport whose queue this is, for
        /// [`Logger::transport_stats`](crate::Logger::transport_stats) or
        /// [`Logger::remove_transport`](crate::Logger::remove_transport).
        /// Construction returns no handle for the transports it is given, and
        /// this field is one way to learn theirs.
        handle: TransportHandle,
    },
}

/// Multi-subscriber broadcast list for `BackpressureEvent`. The fanout
/// prunes disconnected senders on each emit, so dropping the receiver is
/// the only "unsubscribe" needed.
pub(crate) type EventSenders = Arc<Mutex<Vec<fmpsc::UnboundedSender<BackpressureEvent>>>>;

pub(crate) fn emit_event(senders: &EventSenders, event: BackpressureEvent) {
    let mut s = senders.lock().unwrap();
    s.retain(|tx| tx.unbounded_send(event.clone()).is_ok());
}

/// A runtime-agnostic task spawner: a closure that hands each future to an
/// executor, which has to run it to completion. For a Tokio `Handle` that is
/// `Arc::new(move |fut| { handle.spawn(fut); })`. Where dropping the returned
/// task cancels it, as with `smol::spawn`, detach the task:
/// `Arc::new(|fut| smol::spawn(fut).detach())`.
pub type SpawnFn = Arc<dyn Fn(Pin<Box<dyn Future<Output = ()> + Send + 'static>>) + Send + Sync>;

/// The built-in spawner: runs each future on its own OS thread. Used
/// automatically when no spawner is provided.
///
/// Simple and isolating — a transport that blocks in `poll` can't stall any
/// other. But each transport runs on its own worker thread, so a logger
/// with many transports spawns many OS threads and oversubscribes the scheduler,
/// and fan-out cost then grows faster than the transport count. For many
/// transports, prefer [`pooled_spawner`] (bounded threads, tolerates blocking) or
/// [`single_threaded_spawner`] (fastest, non-blocking sinks only).
pub fn default_spawner() -> SpawnFn {
    Arc::new(|fut: Pin<Box<dyn Future<Output = ()> + Send + 'static>>| {
        std::thread::spawn(move || {
            futures::executor::block_on(fut);
        });
    })
}

type SpawnedFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// Spawn one OS thread running a cooperative executor (a `FuturesUnordered`
/// pumped by an mpsc channel) and return the sender that feeds futures to it.
/// Shared by [`single_threaded_spawner`] and [`pooled_spawner`].
fn spawn_cooperative_executor(name: String) -> fmpsc::UnboundedSender<SpawnedFuture> {
    let (tx, rx) = fmpsc::unbounded::<SpawnedFuture>();
    std::thread::Builder::new()
        .name(name)
        .spawn(move || {
            futures::executor::block_on(async move {
                let mut rx = rx;
                let mut tasks = futures::stream::FuturesUnordered::new();
                loop {
                    futures::select! {
                        incoming = rx.next() => match incoming {
                            // An unwind out of one future would end the thread
                            // and every other worker on it.
                            Some(fut) => tasks.push(AssertUnwindSafe(fut).catch_unwind()),
                            None => break,
                        },
                        _ = tasks.select_next_some() => {},
                    }
                }
                while tasks.next().await.is_some() {}
            });
        })
        .expect("failed to spawn winston executor thread");
    tx
}

/// Single-threaded spawner: every spawned future runs on one shared OS thread,
/// multiplexed cooperatively via a `FuturesUnordered` set.
///
/// The fastest option for fully async / non-blocking transports: no thread
/// per transport. But every worker shares the one thread, so a
/// transport that performs synchronous blocking I/O inside `poll` stalls every
/// other task — pick [`default_spawner`] or [`pooled_spawner`] in that case.
/// A panic in one transport ends that transport only.
pub fn single_threaded_spawner() -> SpawnFn {
    let tx = spawn_cooperative_executor("winston-executor".into());
    Arc::new(move |fut| {
        let _ = tx.unbounded_send(fut);
    })
}

/// Bounded-pool spawner: `n` cooperative executor threads, with spawned futures
/// distributed round-robin.
///
/// Caps total threads at `n` regardless of transport count, so it does **not**
/// oversubscribe the scheduler the way [`default_spawner`] does at many
/// transports — while a transport that blocks in `poll` stalls only the tasks
/// sharing its worker, not all of them (unlike [`single_threaded_spawner`]). The
/// scalable middle ground: prefer it for loggers with many transports,
/// especially a mix of blocking and non-blocking sinks. A panic in one transport
/// ends that transport only.
///
/// `n` is clamped to at least 1; a good value is roughly the core count.
pub fn pooled_spawner(n: usize) -> SpawnFn {
    let n = n.max(1);
    let senders: Vec<_> = (0..n)
        .map(|i| spawn_cooperative_executor(format!("winston-executor-{i}")))
        .collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    Arc::new(move |fut| {
        let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % n;
        let _ = senders[idx].unbounded_send(fut);
    })
}

/// A transport registered with the Logger: its routing configuration and the
/// queue that feeds it.
pub(crate) struct Route {
    pub(crate) handle: TransportHandle,
    /// What the route was built from, to recognise a clone of it.
    source: LoggerTransport,
    pub(crate) level: Option<String>,
    pub(crate) format: Option<Arc<FormatPipeline>>,
    /// Read side of the transport, extracted before the worker took ownership.
    pub(crate) query_handle: Option<Arc<dyn DynQueryHandle>>,
    pub(crate) sink: Arc<dyn Sink<FormattedEntry>>,
    /// Set for a queued route. Its worker drains the queue and closes the
    /// transport once `sink` is dropped, so it needs no call to close.
    queue: Option<WatchedQueue>,
    /// Whether the transport wants a rendered line; see `TransportEntry::RENDERS`.
    pub(crate) renders: bool,
}

/// Build one route from a `LoggerTransport`: spawn its worker on `spawn_fn` and
/// wire its mailbox at the transport's `queue_capacity`. Returns `None` if the
/// transport's worker builder was already consumed (e.g. a duplicate add), which
/// is reported.
pub(crate) fn build_route(
    spawn_fn: &SpawnFn,
    stats_map: &TransportStatsMap,
    event_senders: &EventSenders,
    handle: TransportHandle,
    transport: LoggerTransport,
) -> Option<Arc<Route>> {
    let source = transport.clone();
    let level = transport.get_level().cloned();
    let format = transport.get_format();
    let query_handle = transport.query_handle().cloned();
    let overflow = transport.overflow_policy();
    let capacity = transport.queue_capacity();
    let on_error = transport.error_hook().cloned();
    let renders = transport.renders();
    let Some(backend) = transport.take_backend() else {
        report(format_args!(
            "[winston] a transport that is already attached was skipped"
        ));
        return None;
    };

    let stats = stats_map
        .write()
        .unwrap()
        .entry(handle)
        .or_insert_with(|| Arc::new(TransportStatsInner::default()))
        .clone();
    if let Some(hook) = on_error {
        let _ = stats.on_error.set(hook);
    }

    let (sink, queue): (Arc<dyn Sink<FormattedEntry>>, _) = match backend {
        Backend::Worker(builder) => {
            let queued = Queued::spawn(
                builder,
                spawn_fn,
                capacity,
                overflow,
                Some(handle),
                stats,
                Some(Arc::clone(event_senders)),
            );
            let queue = queued.watch();
            (Arc::new(queued), Some(queue))
        }
        Backend::Direct(inner) => (Arc::new(Counted { inner, stats }), None),
    };
    Some(Arc::new(Route {
        handle,
        source,
        level,
        format,
        query_handle,
        sink,
        queue,
        renders,
    }))
}

impl Route {
    pub(crate) fn runs(&self, transport: &LoggerTransport) -> bool {
        self.source.is_clone_of(transport)
    }

    /// The same running transport under the level and format of `transport`. Its
    /// queue was sized when it was attached, so other queue settings are
    /// reported and not applied.
    pub(crate) fn with_settings_of(&self, transport: &LoggerTransport) -> Arc<Route> {
        if transport.queue_capacity() != self.source.queue_capacity()
            || transport.overflow_policy() != self.source.overflow_policy()
        {
            report(format_args!(
                "[winston] a transport already attached keeps its queue capacity and overflow policy"
            ));
        }
        Arc::new(Route {
            handle: self.handle,
            source: self.source.clone(),
            level: transport.get_level().cloned(),
            format: transport.get_format(),
            query_handle: self.query_handle.clone(),
            sink: Arc::clone(&self.sink),
            queue: self.queue.clone(),
            renders: self.renders,
        })
    }
}

/// Feeds a direct sink's outcome into the route's stats, which a queued route
/// updates itself.
struct Counted {
    inner: Arc<dyn Sink<FormattedEntry>>,
    stats: Arc<TransportStatsInner>,
}

impl Sink<FormattedEntry> for Counted {
    fn offer(&self, entry: FormattedEntry) -> Offer {
        let offer = self.inner.offer(entry);
        match offer {
            Offer::Accepted => record(&self.stats, Settled::Accepted),
            Offer::Dropped => record(&self.stats, Settled::Dropped),
            Offer::Pending(inner) => {
                return Offer::Pending(Box::new(CountedPending {
                    inner,
                    stats: Arc::clone(&self.stats),
                }))
            }
            Offer::Filtered | Offer::Closed => {}
        }
        offer
    }

    fn flush(&self) -> BoxFuture<'_, ()> {
        self.inner.flush()
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        self.inner.close()
    }
}

/// Counts what a direct sink did with an entry it took or discarded.
fn record(stats: &TransportStatsInner, outcome: Settled) {
    let total = match outcome {
        Settled::Accepted => &stats.dispatched_total,
        Settled::Dropped => &stats.failed_total,
        Settled::Closed => return,
    };
    total.fetch_add(1, Ordering::Relaxed);
}

/// A direct sink's pending offer, counted once it settles.
struct CountedPending {
    inner: Box<dyn Pending>,
    stats: Arc<TransportStatsInner>,
}

impl Pending for CountedPending {
    fn block(self: Box<Self>) -> Settled {
        let outcome = self.inner.block();
        record(&self.stats, outcome);
        outcome
    }

    #[cfg(feature = "async-log")]
    fn wait(self: Box<Self>) -> BoxFuture<'static, Settled> {
        Box::pin(async move {
            let mut guard = CancelGuard::armed(&self.stats);
            let outcome = self.inner.wait().await;
            guard.disarm();
            record(&self.stats, outcome);
            outcome
        })
    }
}

/// An entry after the global transforms ran once. `severity` is that of the
/// level the entry was logged at, which the level gate reads even when a
/// transform rewrites the level.
#[derive(Clone)]
struct Staged {
    severity: Option<u8>,
    enriched: Arc<LogInfo>,
}

/// Whether an entry of `severity` passes `threshold`. Neither a level the table
/// lacks nor an empty table admits anything.
fn admits(threshold: Option<u8>, severity: Option<u8>) -> bool {
    matches!((severity, threshold), (Some(severity), Some(threshold)) if severity <= threshold)
}

/// Admits a staged entry when its original level passes the route's threshold:
/// the route's own level if the table has it, else the logger's.
struct LevelGate {
    threshold: Option<u8>,
    inner: Arc<dyn Sink<Staged>>,
}

impl Sink<Staged> for LevelGate {
    fn offer(&self, staged: Staged) -> Offer {
        if admits(self.threshold, staged.severity) {
            self.inner.offer(staged)
        } else {
            Offer::Filtered
        }
    }

    fn flush(&self) -> BoxFuture<'_, ()> {
        self.inner.flush()
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        self.inner.close()
    }
}

/// Stage 2 of the two-pass format (ADR 0008): compose the route's format on the
/// already-global-transformed entry and finalize it.
///
/// - **Route has a format** → run its transforms, then its finalizer
///   (authoritative, `None` included). A route transform that drops the entry is
///   [`Offer::Filtered`].
/// - **No route format** → inherit the global finalizer (its transforms already
///   ran); with no global finalizer either, passthrough.
struct StagedFormat {
    route_format: Option<Arc<FormatPipeline>>,
    global_format: Option<Arc<FormatPipeline>>,
    /// False for a structured transport: only the route's transforms run, and
    /// no line is rendered.
    renders: bool,
    inner: Arc<dyn Sink<FormattedEntry>>,
}

impl Sink<Staged> for StagedFormat {
    fn offer(&self, staged: Staged) -> Offer {
        // Copies only while another route still holds the entry.
        let enriched = Arc::unwrap_or_clone(staged.enriched);
        let entry = match (&self.route_format, &self.global_format) {
            (Some(rf), _) if !self.renders => rf
                .transform(enriched)
                .map(|info| FormattedEntry::new(info, None)),
            (Some(rf), _) => rf.apply(enriched),
            (None, Some(gf)) if self.renders => gf.finalize(enriched),
            _ => Some(FormattedEntry::new(enriched, None)),
        };
        match entry {
            Some(entry) => self.inner.offer(entry),
            None => Offer::Filtered,
        }
    }

    fn flush(&self) -> BoxFuture<'_, ()> {
        self.inner.flush()
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        self.inner.close()
    }
}

/// Immutable routing state for the hot dispatch path. Held by `Logger`
/// behind an `ArcSwap`: `log()` does a single lock-free `load_full`, then
/// dispatches against the loaded `Routing`. A `Block`-policy park holds only
/// this `Arc`, never a lock, so a parked producer can't stall admin
/// operations. Admin operations rebuild a `Routing` and `store` it under a
/// serialising mutex.
pub(crate) struct Routing {
    pub(crate) routes: Vec<Arc<Route>>,
    /// One gate-format-queue chain per route.
    fanout: Fanout<Staged>,
    pub(crate) global_format: Option<Arc<FormatPipeline>>,
    pub(crate) global_level: Option<String>,
    pub(crate) levels: LoggerLevels,
    /// Most permissive severity any route admits; `None` when the level table is
    /// empty and nothing is admitted. Derived from the fields above.
    min_severity: Option<u8>,
    /// Entries logged while there is no transport.
    pub(crate) hold: Arc<Hold>,
    pub(crate) event_senders: EventSenders,
}

impl Routing {
    pub(crate) fn new(
        routes: Vec<Arc<Route>>,
        global_format: Option<Arc<FormatPipeline>>,
        global_level: Option<String>,
        levels: LoggerLevels,
        hold: Arc<Hold>,
        event_senders: EventSenders,
    ) -> Self {
        let logger_threshold = levels
            .threshold(global_level.as_deref())
            .map(|(_, severity)| severity);
        let thresholds: Vec<Option<u8>> = routes
            .iter()
            .map(|route| {
                route
                    .level
                    .as_deref()
                    .and_then(|level| levels.get_severity(level))
                    .or(logger_threshold)
            })
            .collect();
        let min_severity = if routes.is_empty() {
            logger_threshold
        } else {
            thresholds.iter().copied().max().flatten()
        };
        let sinks = routes
            .iter()
            .zip(thresholds)
            .map(|(route, threshold)| {
                let queued = Arc::clone(&route.sink);
                let format: Arc<dyn Sink<Staged>> = Arc::new(StagedFormat {
                    route_format: route.format.clone(),
                    global_format: global_format.clone(),
                    renders: route.renders,
                    inner: queued,
                });
                Arc::new(LevelGate {
                    threshold,
                    inner: format,
                }) as Arc<dyn Sink<Staged>>
            })
            .collect();
        Self {
            routes,
            fanout: Fanout::new(sinks),
            global_format,
            global_level,
            levels,
            min_severity,
            hold,
            event_senders,
        }
    }

    /// Cheap check for the caller's hot path: can any route admit `level`?
    /// A level no route admits is discarded before an entry is built.
    pub(crate) fn is_level_enabled(&self, level: &str) -> bool {
        admits(self.min_severity, self.levels.severity_of_entry(level))
    }

    /// Report an empty table, or a logger level the table lacks. An unset level
    /// falling back is not reported.
    pub(crate) fn report_unknown_level(&self) {
        let Some((used, _)) = self.levels.threshold(None) else {
            report(format_args!(
                "[winston] the level table is empty: nothing is logged"
            ));
            return;
        };
        if let Some(level) = self.global_level.as_deref() {
            if self.levels.get_severity(level).is_none() {
                report(format_args!(
                    "[winston] level {level:?} is not in the level table; using {used:?}"
                ));
            }
        }
    }

    /// Report each of `routes` whose own level the table lacks.
    pub(crate) fn report_unknown_route_levels(&self, routes: &[Arc<Route>]) {
        // With an empty table there is no logger level to follow.
        if self.levels.threshold(None).is_none() {
            return;
        }
        for level in routes.iter().filter_map(|route| route.level.as_deref()) {
            if self.levels.get_severity(level).is_none() {
                report(format_args!(
                    "[winston] transport level {level:?} is not in the level table; using the logger's level"
                ));
            }
        }
    }

    /// Clone the routing with a different route list, reusing the (small)
    /// global format/level/levels and the shared buffer/event_senders. Used
    /// by `add`/`remove`/`close` to publish a new route list.
    pub(crate) fn with_routes(&self, routes: Vec<Arc<Route>>) -> Self {
        Self::new(
            routes,
            self.global_format.clone(),
            self.global_level.clone(),
            self.levels.clone(),
            Arc::clone(&self.hold),
            Arc::clone(&self.event_senders),
        )
    }

    /// Stage 1 of the two-pass format (ADR 0008): run the **global transforms**
    /// once, so a time- or state-dependent transform (`timestamp`, a sampling
    /// filter) is evaluated a single time and every route observes the same
    /// result. `None` when a global transform drops the entry.
    fn stage(&self, entry: Arc<LogInfo>) -> Option<Staged> {
        let severity = self.levels.severity_of_entry(&entry.level);
        let enriched = match &self.global_format {
            Some(gf) => Arc::new(gf.transform(Arc::unwrap_or_clone(entry))?),
            None => entry,
        };
        Some(Staged { severity, enriched })
    }

    /// Offer one entry to every route, then park the calling thread for each
    /// `Block` route whose mailbox was full. Other routes already have the
    /// entry, so a slow route paces only the caller (ADR 0002). The per-route
    /// workers run independently, so the total wait is the slowest drain, not
    /// the sum (ADR 0003).
    pub(crate) fn dispatch_entry(&self, entry: Arc<LogInfo>) {
        if let Some(staged) = self.stage(entry) {
            self.fanout.offer(staged).block();
        }
    }

    /// Async twin of [`dispatch_entry`](Routing::dispatch_entry): a saturated
    /// `Block` route is awaited instead of parking the thread (ADR 0009).
    #[cfg(feature = "async-log")]
    pub(crate) async fn dispatch_entry_async(&self, entry: Arc<LogInfo>) {
        if let Some(staged) = self.stage(entry) {
            self.fanout.offer(staged).wait().await;
        }
    }

    /// Dispatch entries that [`Hold::release`] returned.
    pub(crate) fn drain(&self, held: Vec<Arc<LogInfo>>) {
        for entry in held {
            self.dispatch_entry(entry);
        }
    }

    /// Empty-message gate, holding with no transport, dispatch. `Err` returns
    /// the entry when this routing has no transport and a newer one does.
    pub(crate) fn process_entry(&self, entry: Arc<LogInfo>) -> Result<(), Arc<LogInfo>> {
        if entry.message.is_empty() && entry.meta.is_empty() {
            return Ok(());
        }
        if self.routes.is_empty() {
            return self.hold.push(entry);
        }
        self.dispatch_entry(entry);
        Ok(())
    }

    /// Async twin of [`process_entry`](Routing::process_entry).
    #[cfg(feature = "async-log")]
    pub(crate) async fn process_entry_async(
        &self,
        entry: Arc<LogInfo>,
    ) -> Result<(), Arc<LogInfo>> {
        if entry.message.is_empty() && entry.meta.is_empty() {
            return Ok(());
        }
        if self.routes.is_empty() {
            return self.hold.push(entry);
        }
        self.dispatch_entry_async(entry).await;
        Ok(())
    }

    /// Flush every route: resolves when each worker has written earlier
    /// entries, called the transport's `flush` and acked.
    pub(crate) fn flush_all(&self) -> BoxFuture<'_, ()> {
        self.fanout.flush()
    }
}

/// The close of one route, as seen by callers that did not start it.
#[derive(Clone)]
pub(crate) enum Closing {
    Queued(WatchedQueue),
    /// Done when the sink's `close` has finished, or was abandoned.
    Direct(Completion),
}

impl Closing {
    pub(crate) fn is_done(&self) -> bool {
        match self {
            Closing::Queued(queue) => queue.worker_done.is_done(),
            Closing::Direct(closed) => closed.is_done(),
        }
    }

    pub(crate) async fn close(&self) {
        match self {
            Closing::Queued(queue) => queue.close().await,
            Closing::Direct(closed) => closed.wait().await,
        }
    }

    pub(crate) async fn flush(&self) {
        match self {
            Closing::Queued(queue) => queue.flush().await,
            Closing::Direct(closed) => closed.wait().await,
        }
    }
}

/// Routes that no longer receive entries and have to be closed.
pub(crate) struct Retired {
    /// A direct route carries the reporter of its close.
    routes: Vec<(Arc<Route>, Option<Reporter>)>,
    closing: Vec<Closing>,
}

impl Retired {
    pub(crate) fn new(routes: Vec<Arc<Route>>) -> Self {
        let mut closing = Vec::with_capacity(routes.len());
        let routes = routes
            .into_iter()
            .map(|route| {
                let reporter = match &route.queue {
                    Some(queue) => {
                        closing.push(Closing::Queued(queue.clone()));
                        None
                    }
                    None => {
                        let (reporter, closed) = completion::channel();
                        closing.push(Closing::Direct(closed));
                        Some(reporter)
                    }
                };
                (route, reporter)
            })
            .collect();
        Self { routes, closing }
    }

    /// One per route, for callers that come later.
    pub(crate) fn closing(&self) -> &[Closing] {
        &self.closing
    }

    /// Flush and close every route in parallel, then drop its stats entry. One
    /// slow transport doesn't compound shutdown latency for the others.
    pub(crate) async fn close(self, stats_map: &TransportStatsMap) {
        let handles = self.handles();
        futures::future::join_all(
            self.routes
                .into_iter()
                .map(|(r, done)| close_route(r, done)),
        )
        .await;
        forget_stats(&handles, stats_map);
    }

    /// Blocking [`close`](Retired::close). On a thread that is delivering an
    /// entry it does not wait, because that thread can be the one that drains a
    /// queue. [`closing`](Retired::closing) then tells when it is over.
    pub(crate) fn close_sync(self, spawn_fn: &SpawnFn, stats_map: &TransportStatsMap) {
        if self.routes.is_empty() {
            return;
        }
        if !is_delivering() {
            futures::executor::block_on(self.close(stats_map));
            return;
        }
        let handles = self.handles();
        for (route, done) in self.routes {
            // A queued route is closed by its drop.
            if done.is_some() {
                let mut close = close_route(route, done).boxed();
                if (&mut close).now_or_never().is_none() {
                    spawn_fn(close);
                }
            }
        }
        forget_stats(&handles, stats_map);
    }

    fn handles(&self) -> Vec<TransportHandle> {
        self.routes.iter().map(|(route, _)| route.handle).collect()
    }
}

async fn close_route(route: Arc<Route>, done: Option<Reporter>) {
    match done {
        None => route.sink.close().await,
        Some(done) => {
            mark_close(route.sink.close()).await;
            drop(done);
        }
    }
}

fn forget_stats(handles: &[TransportHandle], stats_map: &TransportStatsMap) {
    let mut map = stats_map.write().unwrap();
    for handle in handles {
        map.remove(handle);
    }
}

/// Write to stderr. `eprintln!` panics once stderr's reader is gone, which
/// would abandon the entries being handled.
pub(crate) fn report(message: std::fmt::Arguments<'_>) {
    let _ = writeln!(std::io::stderr(), "{message}");
}

pub(crate) const HOLD_CAPACITY: usize = 1024;

/// Entries logged while the logger has no transport. The earliest
/// [`HOLD_CAPACITY`] are kept, so that startup entries survive.
///
/// The phase and the published routing change in a fixed order, so that an
/// entry is either held before the hold is emptied or sees the routing that has
/// transports: [`open`](Hold::open) comes before publishing a routing without
/// routes, [`release`](Hold::release) after publishing one with routes.
#[derive(Default)]
pub(crate) struct Hold(Mutex<HoldState>);

#[derive(Default)]
struct HoldState {
    entries: VecDeque<Arc<LogInfo>>,
    /// Entries refused since the hold was last emptied.
    dropped: u64,
    phase: Phase,
}

#[derive(Default)]
enum Phase {
    #[default]
    Holding,
    Routed,
    Closed,
}

impl Hold {
    /// `Err` returns the entry when a routing with transports is published.
    fn push(&self, entry: Arc<LogInfo>) -> Result<(), Arc<LogInfo>> {
        let first;
        {
            let mut state = self.0.lock().unwrap();
            match state.phase {
                Phase::Routed => return Err(entry),
                Phase::Closed => return Ok(()),
                Phase::Holding => {}
            }
            first = state.entries.is_empty();
            if state.entries.len() < HOLD_CAPACITY {
                state.entries.push_back(entry);
            } else {
                state.dropped += 1;
            }
        }
        if first {
            report(format_args!(
                "[winston] no transport: holding up to {HOLD_CAPACITY} entries for the next one"
            ));
        }
        Ok(())
    }

    pub(crate) fn open(&self) {
        self.0.lock().unwrap().phase = Phase::Holding;
    }

    /// The held entries, for the routing just published.
    pub(crate) fn release(&self) -> Vec<Arc<LogInfo>> {
        let (held, dropped) = self.leave(Phase::Routed);
        if dropped > 0 {
            report(format_args!(
                "[winston] dropped {dropped} entries logged with no transport"
            ));
        }
        held
    }

    /// Discard what is held, and everything pushed from here on.
    pub(crate) fn close(&self) {
        let (held, dropped) = self.leave(Phase::Closed);
        let lost = held.len() as u64 + dropped;
        if lost > 0 {
            report(format_args!(
                "[winston] closed with no transport: {lost} entries lost"
            ));
        }
    }

    fn leave(&self, phase: Phase) -> (Vec<Arc<LogInfo>>, u64) {
        let mut state = self.0.lock().unwrap();
        state.phase = phase;
        (
            state.entries.drain(..).collect(),
            std::mem::take(&mut state.dropped),
        )
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.0.lock().unwrap().entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{delivery::Mark, logger_options::OverflowPolicy};
    use winston_transport::{Medium, Transport, TransportResult};

    struct Null;

    impl Transport for Null {
        const MEDIUM: Medium = Medium::Local;

        async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
            Ok(())
        }
    }

    /// A route on a full one-slot queue whose worker runs only when polled, and
    /// an entry waiting for the slot.
    struct Waiting {
        stats: Arc<TransportStatsInner>,
        queue: Queued,
        workers: Arc<Mutex<Vec<SpawnedFuture>>>,
        pending: Offer,
    }

    impl Waiting {
        fn new() -> Self {
            let workers = Arc::new(Mutex::new(Vec::new()));
            let spawned = Arc::clone(&workers);
            let spawn: SpawnFn = Arc::new(move |worker| spawned.lock().unwrap().push(worker));
            let queue = Queued::new(Null, &spawn, 1, OverflowPolicy::Block);
            let stats = Arc::new(TransportStatsInner::default());
            let route = Counted {
                inner: Arc::new(queue.clone()),
                stats: Arc::clone(&stats),
            };
            let offer =
                |message| route.offer(FormattedEntry::new(LogInfo::new("info", message), None));
            assert!(matches!(offer("first"), Offer::Accepted));
            let pending = offer("second");
            assert!(matches!(pending, Offer::Pending(_)));
            Self {
                stats,
                queue,
                workers,
                pending,
            }
        }
    }

    /// Polls the worker once, which drains the queue.
    fn run(workers: &Mutex<Vec<SpawnedFuture>>) {
        let _ = (&mut workers.lock().unwrap()[0]).now_or_never();
    }

    #[test]
    fn an_entry_that_waited_is_counted_as_dispatched() {
        let waiting = Waiting::new();
        run(&waiting.workers);

        waiting.pending.block();

        assert_eq!(waiting.stats.snapshot().dispatched_total, 2);
    }

    #[test]
    fn a_waiting_entry_dropped_on_a_delivering_thread_is_counted_as_failed() {
        let waiting = Waiting::new();
        let _mark = Mark::writer();

        waiting.pending.block();

        let stats = waiting.stats.snapshot();
        assert_eq!((stats.dispatched_total, stats.failed_total), (1, 1));
    }

    #[test]
    fn a_waiting_entry_refused_by_a_closing_queue_is_not_counted() {
        let waiting = Waiting::new();
        let mut close = waiting.queue.close();
        assert!((&mut close).now_or_never().is_none());
        run(&waiting.workers);
        assert!((&mut close).now_or_never().is_none());

        waiting.pending.block();

        let stats = waiting.stats.snapshot();
        assert_eq!((stats.dispatched_total, stats.failed_total), (1, 0));
    }

    #[cfg(feature = "async-log")]
    #[test]
    fn an_awaited_entry_is_counted_as_dispatched() {
        let waiting = Waiting::new();
        run(&waiting.workers);

        futures::executor::block_on(waiting.pending.wait());

        assert_eq!(waiting.stats.snapshot().dispatched_total, 2);
    }

    #[cfg(feature = "async-log")]
    #[test]
    fn a_cancelled_wait_is_counted_as_cancelled() {
        let waiting = Waiting::new();
        let mut wait = Box::pin(waiting.pending.wait());
        assert!((&mut wait).now_or_never().is_none());

        drop(wait);

        assert_eq!(waiting.stats.snapshot().cancelled_total, 1);
    }
}
