use crate::{
    delivery::{in_close, is_delivering},
    logger_builder::LoggerBuilder,
    logger_options::{LoggerOptions, OverflowPolicy},
    logger_transport::{IntoLoggerTransport, LoggerTransport},
    pipeline::{
        self, build_route, BackpressureEvent, Closing, EventSenders, Retired, Routing,
        TransportStats, TransportStatsMap,
    },
};
use arc_swap::ArcSwap;
use futures::channel::mpsc as fmpsc;
use futures::future::join_all;
use logform::{json, IntoFormatPipeline, LogInfo, Meta};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
};
use winston_transport::{DynQueryHandle, LogQuery, Transport, TransportError};

static NEXT_TRANSPORT_ID: AtomicUsize = AtomicUsize::new(0);

/// Identifies one attached transport. Pass it to
/// [`Logger::remove_transport`] or [`Logger::transport_stats`]. It also appears
/// in [`TransportQueryResult`] and [`BackpressureEvent`].
///
/// [`Logger::add_transport`] and the chain started by [`Logger::transport`] return
/// one. For a transport given to the builder or to [`LoggerOptions`], the handle
/// is seen only in query results and backpressure events. Loggers never share a
/// handle.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct TransportHandle(pub(crate) usize);

impl TransportHandle {
    pub(crate) fn new() -> Self {
        TransportHandle(NEXT_TRANSPORT_ID.fetch_add(1, Ordering::Relaxed))
    }
}

/// One transport's answer to [`Logger::query`].
#[derive(Debug)]
#[non_exhaustive]
pub struct TransportQueryResult {
    /// The transport that was asked.
    pub handle: TransportHandle,
    /// Its matching entries, or why reading them failed. One transport's
    /// failure does not discard the others' results.
    pub result: Result<Vec<LogInfo>, TransportError>,
}

/// Why [`Logger::flush`] did not flush.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FlushError {
    /// The call came from a thread that is delivering an entry (see
    /// [`is_delivering`](crate::is_delivering)) or closing a sink, where waiting
    /// can deadlock. Nothing was flushed.
    Delivering,
}

impl std::fmt::Display for FlushError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FlushError::Delivering => f.write_str(
                "flush called while delivering an entry, where waiting can deadlock; \
                 await flush_async on the logger the transport forwards to",
            ),
        }
    }
}

impl std::error::Error for FlushError {}

/// Why [`Logger::add_transport`] attached nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AddTransportError {
    /// The logger is closed.
    Closed,
    /// The [`LoggerTransport`], or a clone of it, was attached before.
    AlreadyAttached,
}

impl std::fmt::Display for AddTransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AddTransportError::Closed => f.write_str("the logger is closed"),
            AddTransportError::AlreadyAttached => f.write_str("the transport was already attached"),
        }
    }
}

impl std::error::Error for AddTransportError {}

/// Settings for a transport about to be attached, from [`Logger::transport`].
/// Nothing is attached until `add`.
#[must_use = "nothing is attached until `add` is called"]
pub struct TransportBuilder<'a> {
    logger: &'a Logger,
    logger_transport: LoggerTransport,
}

impl<'a> TransportBuilder<'a> {
    /// See [`LoggerTransport::with_level`].
    pub fn with_level(mut self, level: impl Into<String>) -> Self {
        self.logger_transport = self.logger_transport.with_level(level);
        self
    }

    /// See [`LoggerTransport::with_format`].
    pub fn with_format<F>(mut self, format: F) -> Self
    where
        F: logform::IntoFormatPipeline,
    {
        self.logger_transport = self.logger_transport.with_format(format);
        self
    }

    /// See [`LoggerTransport::with_overflow_policy`].
    pub fn with_overflow_policy(mut self, policy: OverflowPolicy) -> Self {
        self.logger_transport = self.logger_transport.with_overflow_policy(policy);
        self
    }

    /// See [`LoggerTransport::with_queue_capacity`].
    pub fn with_queue_capacity(mut self, capacity: usize) -> Self {
        self.logger_transport = self.logger_transport.with_queue_capacity(capacity);
        self
    }

    /// Attaches the transport and starts its worker, as
    /// [`Logger::add_transport`] does.
    ///
    /// # Errors
    ///
    /// [`AddTransportError::Closed`] if the logger is closed.
    pub fn add(self) -> Result<TransportHandle, AddTransportError> {
        self.logger.add_transport(self.logger_transport)
    }
}

/// Shared state behind every [`Logger`] handle. Dropping the last handle
/// closes it.
///
/// Routes, levels and format live in one immutable [`Routing`] behind an
/// `ArcSwap`. `log()` does one lock-free load and dispatches against it, with
/// no slot-list copy and no lock, so a `Block`-policy park can't stall admin
/// operations. Every mutation rebuilds a `Routing` under `admin_lock` and
/// stores it.
///
/// See `docs/adr/0002-direct-dispatch-backpressure.md` for the dispatch design.
pub(crate) struct Core {
    routing: ArcSwap<Routing>,

    /// Serialises admin operations (add/remove/configure/close) that rebuild
    /// and `store` the routing. `log()` never takes it.
    admin_lock: parking_lot::Mutex<()>,

    /// Also held by the `Routing` (same `Arc`).
    pub(crate) hold: Arc<pipeline::Hold>,

    is_closed: AtomicBool,

    /// Closes that a `flush` or `close` waits for: the logger's own, and those
    /// of transports removed on a worker, which cannot wait.
    closing: parking_lot::Mutex<Vec<Closing>>,

    /// Spawner the per-transport workers run on, kept for routes added later.
    spawn_fn: pipeline::SpawnFn,

    /// Per-transport counters, shared with each route (same `Arc`).
    pub(crate) stats_map: TransportStatsMap,

    /// Live `BackpressureEvent` subscribers, shared with the `Routing` (same `Arc`).
    pub(crate) event_senders: EventSenders,
}

impl Core {
    fn new(options: Option<LoggerOptions>, spawn_fn: pipeline::SpawnFn) -> Self {
        let options = options.unwrap_or_default();

        let hold = Arc::new(pipeline::Hold::default());
        let stats_map: TransportStatsMap =
            Arc::new(std::sync::RwLock::new(std::collections::HashMap::new()));
        let event_senders: EventSenders = Arc::new(Mutex::new(Vec::new()));

        // Build initial routes inline (no message-passing). Each `build_route`
        // spawns the per-transport worker on `spawn_fn`.
        let mut routes = Vec::new();
        for (handle, transport) in options.transports.unwrap_or_default() {
            match build_route(&spawn_fn, &stats_map, &event_senders, handle, transport) {
                Some(route) => routes.push(route),
                None => pipeline::report_skipped(),
            }
        }

        if !routes.is_empty() {
            hold.release();
        }
        let routing = ArcSwap::from_pointee(Routing::new(
            routes,
            Some(
                options
                    .format
                    .unwrap_or_else(|| Arc::new(json().into_format_pipeline())),
            ),
            options.level,
            options.levels.unwrap_or_default(),
            Arc::clone(&hold),
            Arc::clone(&event_senders),
        ));

        {
            let routing = routing.load();
            routing.report_unknown_level();
            routing.report_unknown_route_levels(&routing.routes);
        }

        Core {
            routing,
            admin_lock: parking_lot::Mutex::new(()),
            hold,
            is_closed: AtomicBool::new(false),
            closing: parking_lot::Mutex::new(Vec::new()),
            spawn_fn,
            stats_map,
            event_senders,
        }
    }

    fn is_closed(&self) -> bool {
        self.is_closed.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn routing(&self) -> Arc<Routing> {
        self.routing.load_full()
    }

    fn log(&self, entry: LogInfo) {
        if self.is_closed() {
            return;
        }
        let routing = self.routing.load_full();
        if !routing.is_level_enabled(&entry.level) {
            return;
        }
        self.process(routing, entry);
    }

    #[cfg(feature = "async-log")]
    async fn log_async(&self, entry: LogInfo) {
        if self.is_closed() {
            return;
        }
        let routing = self.routing.load_full();
        if !routing.is_level_enabled(&entry.level) {
            return;
        }
        let mut routing = routing;
        let mut entry = Arc::new(entry);
        while let Err(back) = routing.process_entry_async(entry).await {
            entry = back;
            routing = self.routing.load_full();
        }
    }

    fn log_prechecked(&self, entry: LogInfo) {
        if self.is_closed() {
            return;
        }
        self.process(self.routing.load_full(), entry);
    }

    fn process(&self, mut routing: Arc<Routing>, entry: LogInfo) {
        let mut entry = Arc::new(entry);
        while let Err(back) = routing.process_entry(entry) {
            entry = back;
            routing = self.routing.load_full();
        }
    }

    fn flush(&self) -> Result<(), FlushError> {
        let closed = self.is_closed();
        // Read before `unfinished`: a route missing from it is already there.
        let routing = self.routing.load_full();
        let unfinished = self.unfinished();
        if closed && unfinished.is_empty() {
            return Ok(());
        }
        if is_delivering() || (in_close() && !unfinished.is_empty()) {
            return Err(FlushError::Delivering);
        }
        if unfinished.is_empty() && routing.routes.is_empty() {
            return Ok(());
        }
        futures::executor::block_on(async {
            if !closed {
                routing.flush_all().await;
            }
            // A route in it can be one that is closing, whose worker ends when
            // nothing can send to it.
            drop(routing);
            join_all(unfinished.iter().map(Closing::flush)).await;
        });
        Ok(())
    }

    async fn flush_async(&self) {
        if !self.is_closed() {
            let routing = self.routing.load_full();
            routing.flush_all().await;
        }
        let unfinished = self.unfinished();
        if self.can_wait(&unfinished) {
            join_all(unfinished.iter().map(Closing::flush)).await;
        }
    }

    /// Record a close that a later `flush` or `close` waits for.
    fn track(&self, retired: &Retired) {
        let mut closing = self.closing.lock();
        closing.retain(|c| !c.is_done());
        closing.extend_from_slice(retired.closing());
    }

    /// Closes that have started and not finished.
    fn unfinished(&self) -> Vec<Closing> {
        let closing = self.closing.lock();
        closing.iter().filter(|c| !c.is_done()).cloned().collect()
    }

    /// Whether there is something to wait for, on a thread that no close can be
    /// waiting for.
    fn can_wait(&self, unfinished: &[Closing]) -> bool {
        !unfinished.is_empty() && !is_delivering() && !in_close()
    }

    /// Mark closed and publish an empty route list. Returns the routes the
    /// caller must close, or `None` when already closed. The routes are closed
    /// outside the admin lock because closing waits on each worker.
    fn begin_close(&self) -> Option<Retired> {
        if self.is_closed() {
            return None;
        }
        let _admin = self.admin_lock.lock();
        if self.is_closed() {
            return None;
        }
        let cur = self.routing.load_full();
        let retired = Retired::new(cur.routes.clone());
        // Tracked first, so whoever sees the logger closed finds it.
        self.track(&retired);
        self.is_closed.store(true, Ordering::Release);
        // Before the empty routing is published, so that an entry which sees it
        // is discarded rather than retried.
        self.hold.close();
        self.routing.store(Arc::new(cur.with_routes(Vec::new())));
        Some(retired)
    }

    /// Close the transports unless a close has started already.
    fn close_once(&self) {
        if let Some(retired) = self.begin_close() {
            retired.close_sync(&self.spawn_fn, &self.stats_map);
        }
    }

    fn close(&self) {
        self.close_once();
        // The check keeps an executor out of the common case: `close` after
        // `close_async` can run inside one.
        let unfinished = self.unfinished();
        if self.can_wait(&unfinished) {
            futures::executor::block_on(join_all(unfinished.iter().map(Closing::close)));
        }
    }

    async fn close_async(&self) {
        if let Some(retired) = self.begin_close() {
            retired.close(&self.stats_map).await;
        }
        let unfinished = self.unfinished();
        if self.can_wait(&unfinished) {
            join_all(unfinished.iter().map(Closing::close)).await;
        }
    }

    async fn query(&self, options: &LogQuery) -> Vec<TransportQueryResult> {
        // The routing is released here: held through a long query, it would keep
        // the worker of a closed route from ending.
        let asked: Vec<_> = self
            .routing
            .load()
            .routes
            .iter()
            .filter_map(|r| r.query_handle.clone().map(|h| (r.handle, h)))
            .collect();
        join_all(asked.into_iter().map(|(handle, query_handle)| async move {
            TransportQueryResult {
                handle,
                result: self.query_one(&*query_handle, options).await,
            }
        }))
        .await
    }

    fn refuse_query(&self) -> Vec<TransportQueryResult> {
        let refused = TransportError::permanent(std::io::Error::other(
            "query_blocking called while delivering an entry, where waiting can deadlock; \
             await query instead",
        ));
        self.routing
            .load()
            .routes
            .iter()
            .filter(|route| route.query_handle.is_some())
            .map(|route| TransportQueryResult {
                handle: route.handle,
                result: Err(refused.clone()),
            })
            .collect()
    }

    async fn query_one(
        &self,
        handle: &dyn DynQueryHandle,
        options: &LogQuery,
    ) -> Result<Vec<LogInfo>, TransportError> {
        // Fast path: in-memory sources skip stream task/channel overhead.
        if let Some(entries) = handle.query_sync(options) {
            return Ok(entries);
        }
        let mut source = handle.query(options)?;
        let mut entries = Vec::new();
        while let Some(entry) = source.next_dyn().await? {
            entries.push(entry);
        }
        Ok(entries)
    }

    fn add_transport(
        &self,
        transport: impl IntoLoggerTransport,
    ) -> Result<TransportHandle, AddTransportError> {
        let handle = TransportHandle::new();
        let logger_transport = transport.into_logger_transport();

        let (routing, held) = {
            let _admin = self.admin_lock.lock();
            if self.is_closed() {
                return Err(AddTransportError::Closed);
            }
            let cur = self.routing.load_full();
            let Some(route) = build_route(
                &self.spawn_fn,
                &self.stats_map,
                &self.event_senders,
                handle,
                logger_transport,
            ) else {
                return Err(AddTransportError::AlreadyAttached);
            };
            let mut routes = cur.routes.clone();
            routes.push(route);
            self.publish(cur.with_routes(routes))
        };
        // Outside the admin lock so a slow Block sink doesn't stall it.
        if let Some(added) = routing.routes.last() {
            routing.report_unknown_route_levels(std::slice::from_ref(added));
        }
        routing.drain(held);

        Ok(handle)
    }

    /// Store `routing` and take the held entries it has routes for. Call with
    /// the admin lock held, on an open logger.
    fn publish(&self, routing: Routing) -> (Arc<Routing>, Vec<Arc<LogInfo>>) {
        let routing = Arc::new(routing);
        if routing.routes.is_empty() {
            self.hold.open();
            self.routing.store(Arc::clone(&routing));
            return (routing, Vec::new());
        }
        self.routing.store(Arc::clone(&routing));
        let held = self.hold.release();
        (routing, held)
    }

    fn transport_stats(&self, handle: TransportHandle) -> Option<TransportStats> {
        self.stats_map
            .read()
            .unwrap()
            .get(&handle)
            .map(|s| s.snapshot())
    }

    fn subscribe_backpressure(&self) -> fmpsc::UnboundedReceiver<BackpressureEvent> {
        let (tx, rx) = fmpsc::unbounded();
        self.event_senders.lock().unwrap().push(tx);
        rx
    }

    /// Routes about to leave the routing of an open logger. A caller that
    /// cannot wait for them to close leaves that to the next `flush` or `close`.
    fn retire(&self, routes: Vec<Arc<pipeline::Route>>) -> Retired {
        let retired = Retired::new(routes);
        if is_delivering() {
            self.track(&retired);
        }
        retired
    }

    fn remove_transport(&self, handle: TransportHandle) -> bool {
        // Publish a routing without the matching route, then close it outside
        // the admin lock (close blocks until the worker exits).
        let retired = {
            let _admin = self.admin_lock.lock();
            let cur = self.routing.load_full();
            let mut taken = None;
            let mut kept = Vec::with_capacity(cur.routes.len());
            for route in &cur.routes {
                if taken.is_none() && route.handle == handle {
                    taken = Some(Arc::clone(route));
                } else {
                    kept.push(Arc::clone(route));
                }
            }
            taken.map(|route| {
                let retired = self.retire(vec![route]);
                if !self.is_closed() {
                    self.publish(cur.with_routes(kept));
                }
                retired
            })
        };
        match retired {
            Some(retired) => {
                retired.close_sync(&self.spawn_fn, &self.stats_map);
                true
            }
            None => false,
        }
    }

    /// The routes for `listed`, and those of `current` it leaves out. A transport
    /// already running here goes on running.
    fn replace_routes(
        &self,
        current: &[Arc<pipeline::Route>],
        listed: Vec<(TransportHandle, LoggerTransport)>,
    ) -> (Vec<Arc<pipeline::Route>>, Vec<Arc<pipeline::Route>>) {
        let clearing = listed.is_empty();
        let mut left = current.to_vec();
        let mut routes = Vec::with_capacity(listed.len());
        for (handle, transport) in listed {
            if let Some(at) = left.iter().position(|route| route.runs(&transport)) {
                routes.push(left.remove(at).with_settings_of(&transport));
            } else {
                match build_route(
                    &self.spawn_fn,
                    &self.stats_map,
                    &self.event_senders,
                    handle,
                    transport,
                ) {
                    Some(route) => routes.push(route),
                    None => pipeline::report_skipped(),
                }
            }
        }
        // With none of them attached, closing the current ones would leave the
        // logger silent.
        if routes.is_empty() && !clearing {
            return (current.to_vec(), Vec::new());
        }
        (routes, left)
    }

    fn configure(&self, options: LoggerOptions) {
        let table_set = options.levels.is_some();
        let level_set = table_set || options.level.is_some();
        let transports_set = options.transports.is_some();

        // Merge, build and publish under one admin lock hold, so a concurrent
        // add/remove can't land between reading the current routing and
        // storing the new one.
        let (retired, routing, held) = {
            let _admin = self.admin_lock.lock();
            if self.is_closed() {
                return;
            }
            let cur = self.routing.load_full();

            let (routes, old_routes) = match options.transports {
                Some(listed) => self.replace_routes(&cur.routes, listed),
                None => (cur.routes.clone(), Vec::new()),
            };

            let retired = self.retire(old_routes);
            let (routing, held) = self.publish(Routing::new(
                routes,
                options.format.or_else(|| cur.global_format.clone()),
                options.level.or_else(|| cur.global_level.clone()),
                options.levels.unwrap_or_else(|| cur.levels.clone()),
                Arc::clone(&self.hold),
                Arc::clone(&self.event_senders),
            ));
            (retired, routing, held)
        };

        if level_set {
            routing.report_unknown_level();
        }
        if table_set || transports_set {
            routing.report_unknown_route_levels(&routing.routes);
        }
        retired.close_sync(&self.spawn_fn, &self.stats_map);
        routing.drain(held);
    }
}

impl Drop for Core {
    /// Does not wait for a close that is already in progress: whoever abandoned
    /// a `close_async` on a hung transport must be able to drop the logger.
    fn drop(&mut self) {
        self.close_once();
    }
}

/// A logger handle. Cloning is cheap and every clone shares the same
/// transports, levels and format. The transports close when the last handle
/// drops.
///
/// [`child`](Logger::child) returns a handle that adds fixed metadata to every
/// entry it logs.
#[derive(Clone)]
pub struct Logger {
    pub(crate) core: Arc<Core>,
    bindings: Meta,
}

impl Logger {
    /// A logger with `options`. `None` is the same as [`LoggerOptions::new`]: level
    /// `info`, JSON without a timestamp, no transports, and the levels `error` (0),
    /// `warn` (1), `info` (2), `debug` (3) and `trace` (4). Level names are
    /// case-sensitive.
    ///
    /// Workers run on [`default_spawner`](crate::default_spawner), one OS thread per
    /// queued transport, including transports added later. Use
    /// [`new_with_spawner`](Logger::new_with_spawner) to choose another.
    pub fn new(options: Option<LoggerOptions>) -> Self {
        Self::new_with_spawner(options, pipeline::default_spawner())
    }

    /// Like [`new`](Logger::new), with workers run by `spawn_fn`. Use it to put them
    /// on an async runtime or on a bounded number of threads
    /// ([`pooled_spawner`](crate::pooled_spawner),
    /// [`single_threaded_spawner`](crate::single_threaded_spawner)).
    /// [`SpawnFn`](crate::SpawnFn) shows the closures for Tokio and smol.
    ///
    /// The logger keeps `spawn_fn` and uses it for transports added later too. Each
    /// queued transport's worker is one future passed to it. A transport made with
    /// [`from_sink`](LoggerTransport::from_sink) has no worker, but a `close` of it
    /// that a transport starts and that does not finish at once is passed to
    /// `spawn_fn`. The workers for the transports in `options` are spawned before this
    /// returns, so a runtime that `spawn_fn` relies on must exist already.
    ///
    /// `spawn_fn` must run each future to completion. A worker that is never polled
    /// writes nothing, and `flush` and `close` then wait for it forever. If the
    /// workers run on the current thread, use
    /// [`flush_async`](Logger::flush_async) and
    /// [`close_async`](Logger::close_async).
    pub fn new_with_spawner(options: Option<LoggerOptions>, spawn_fn: pipeline::SpawnFn) -> Self {
        Logger {
            core: Arc::new(Core::new(options, spawn_fn)),
            bindings: Meta::new(),
        }
    }

    /// The usual way to make a logger. Chain `level`, `levels`, `format`,
    /// `transport`, `queryable_transport`, `transports` and `spawner`, then call
    /// `build`. What is left unset takes the defaults of [`new`](Logger::new).
    ///
    /// ```
    /// use winston::{transports::stdout, Logger};
    ///
    /// let logger = Logger::builder().level("debug").transport(stdout()).build();
    /// assert!(logger.is_level_enabled("debug"));
    /// ```
    pub fn builder() -> LoggerBuilder {
        LoggerBuilder::new()
    }

    /// A handle that adds `bindings` to every entry it logs. A key the entry
    /// already carries wins over a binding, and `bindings` win over the
    /// parent's. The child shares this logger's transports. Dropping it leaves
    /// them open while another handle lives, but [`close`](Logger::close) on it
    /// closes the logger for every handle.
    pub fn child(&self, bindings: Meta) -> Logger {
        let mut merged = self.bindings.clone();
        for (key, value) in &bindings {
            merged.insert(key.to_string(), value.clone());
        }
        Logger {
            core: Arc::clone(&self.core),
            bindings: merged,
        }
    }

    fn bound(&self, mut entry: LogInfo) -> LogInfo {
        for (key, value) in &self.bindings {
            if !entry.meta.contains_key(key) {
                entry.meta.insert(key.to_string(), value.clone());
            }
        }
        entry
    }

    /// Whether any transport takes an entry at `level`. With no transport, as
    /// on a closed logger, the logger's level decides.
    ///
    /// A name the level table lacks is never enabled, and the first time one is
    /// asked about or logged it is reported on stderr, for up to 16 names per
    /// table.
    pub fn is_level_enabled(&self, level: &str) -> bool {
        self.core.routing.load().is_level_enabled(level)
    }

    /// Sync dispatch to every transport. Under `OverflowPolicy::Block` this
    /// parks the calling thread on the transport's `Condvar` until room appears
    /// — the slowest Block transport sets the producer's rate.
    ///
    /// # From a transport
    ///
    /// Called by a transport or a writer while it delivers an entry (see
    /// [`is_delivering`](crate::is_delivering)), it does not wait for room, since
    /// the calling thread can be the one that makes it. An entry that finds the
    /// queue full is dropped and counted in
    /// [`dropped_total`](crate::TransportStats::dropped_total).
    ///
    /// This holds for every logger, so a transport that forwards to another
    /// logger with `log` loses entries as soon as that logger's queue is full.
    /// Forward with `log_async`, from the `async-log` feature, which waits.
    ///
    /// Only calls on the delivering thread are covered. Work that a transport
    /// moves to another thread, for example with `spawn_blocking`, waits for
    /// room like any other caller. If the transport then waits for that work and
    /// the entry goes to the transport's own full queue, neither finishes. The
    /// same holds for a transport that waits for a thread calling `flush`,
    /// `close` or their async twins on the logger that feeds it.
    #[cfg_attr(
        feature = "async-log",
        doc = "",
        doc = "On an async runtime, prefer [`log_async`](Logger::log_async), which yields the",
        doc = "task under a saturated `Block` transport instead of parking the worker."
    )]
    pub fn log(&self, entry: LogInfo) {
        self.core.log(self.bound(entry));
    }

    /// Async dispatch to every transport — the cooperative twin of [`log`](Logger::log).
    ///
    /// Behaves exactly like `log`, except a saturated `OverflowPolicy::Block`
    /// transport makes this **yield the task** (awaiting mailbox room) instead
    /// of parking the calling thread. Use it on an async runtime, where parking
    /// a worker on a slow `Block` sink would stall the executor (and deadlock a
    /// single-threaded runtime); sync callers keep using [`log`](Logger::log).
    ///
    /// It awaits room to *enqueue*, never the sink *write* — the same hand-off
    /// point as `log`; await-until-durable is [`flush`](Logger::flush_async).
    /// A sink added with [`from_sink`](LoggerTransport::from_sink) has no queue:
    /// it writes on the calling thread, as under `log`.
    ///
    /// # Cancellation
    ///
    /// Lossless under backpressure, **not** under cancellation. The awaiting
    /// future holds the entry; if it is dropped (a `select!` loser, a `timeout`,
    /// an aborted task) *while a transport is backpressured*, that transport's
    /// entry is lost — never enqueued. An entry is only at risk while its target
    /// mailbox is full; an un-backpressured `log_async` enqueues on the first
    /// poll and cannot be cancel-lost.
    ///
    /// - **Counted, not silent** — a cancellation-loss increments the transport's
    ///   [`cancelled_total`](crate::TransportStats::cancelled_total), distinct
    ///   from `dropped_total` (policy drops).
    /// - **Best-effort per transport** — on cancellation the entry stays in
    ///   every transport that already accepted it and is dropped only for those
    ///   still awaiting room; partial delivery across transports is possible.
    /// - **No retry handle** — a cancelled `log_async` does not return the entry.
    ///
    /// Closing the logger does not wait for a future still awaiting room. A
    /// queue that closes meanwhile refuses its entry, which is not counted, and
    /// the future returns when it is next polled.
    ///
    /// # From a transport
    ///
    /// A transport must not await this on a logger whose entries reach that
    /// transport again. It would wait for room that only its own worker can make.
    #[cfg(feature = "async-log")]
    pub async fn log_async(&self, entry: LogInfo) {
        self.core.log_async(self.bound(entry)).await;
    }

    /// Constructs and logs an entry only if the level passes the filter.
    /// The closure is never called for levels that would be discarded.
    pub fn log_lazy(&self, level: &str, f: impl FnOnce() -> LogInfo) {
        if self.is_level_enabled(level) {
            self.log(f());
        }
    }

    /// [`log`](Logger::log) without the logger-level pre-filter, for a caller
    /// that has already called [`is_level_enabled`](Logger::is_level_enabled).
    ///
    /// Each transport's own level still applies. While the logger has no
    /// transport the entry is held even if its level is disabled.
    pub fn log_prechecked(&self, entry: LogInfo) {
        self.core.log_prechecked(self.bound(entry));
    }

    /// Synchronous flush: block until every transport has written the entries
    /// accepted so far and flushed. On a closed logger it waits for a close that
    /// is still in progress, whoever started it, and then returns `Ok`. If another
    /// call still holds a closing transport's queue, such as a suspended
    /// `log_async` or a second `flush`, it can return once the accepted entries
    /// are written and flushed, before the transport is closed.
    ///
    /// Once a transport has closed the logger and no other call holds the queue,
    /// this waits for the transport's own `close` and does not call its `flush`. A
    /// custom [`close`](crate::Transport::close) has to flush for itself.
    ///
    /// Blocks the calling thread until the workers finish, so on an async
    /// runtime use [`flush_async`](Logger::flush_async). It never returns on a
    /// thread that a worker needs, such as a current-thread runtime that runs
    /// the workers.
    ///
    /// # Panics
    ///
    /// Panics if it has to wait inside a `futures` executor, such as
    /// `futures::executor::block_on`, which cannot be nested.
    ///
    /// # Errors
    ///
    /// Returns an error, and flushes nothing, when called by a transport or a
    /// writer while it delivers an entry (see
    /// [`is_delivering`](crate::is_delivering)), even if this is a different
    /// logger from the one that feeds it. A transport that forwards to another
    /// logger awaits [`flush_async`](Logger::flush_async) on that logger instead.
    /// Awaiting it on the logger that feeds the transport never finishes.
    pub fn flush(&self) -> Result<(), FlushError> {
        self.core.flush()
    }

    /// Async twin of [`flush`](Logger::flush): yields the task while the
    /// transports drain.
    ///
    /// It does not park the calling thread, even when a transport's queue is
    /// full, so it finishes on a current-thread runtime that also runs the
    /// workers. It takes as long as the transports take: a transport whose
    /// `log` or `flush` never returns holds it up. A sink added with
    /// [`from_sink`](LoggerTransport::from_sink) does its flush on the calling
    /// thread. Dropping the future stops the wait; entries already queued are
    /// still written.
    ///
    /// Awaited on a closed logger it waits for a close still in progress, except
    /// inside a transport, where it returns at once.
    pub async fn flush_async(&self) {
        self.core.flush_async().await;
    }

    /// Sync teardown: flush, then close every transport. Each worker runs the
    /// transport's `close` (its final durable flush) before exiting. Entries
    /// logged afterwards are discarded. A `log` or `log_async` call that is still
    /// waiting for room when a queue closes is refused, and its entry is not
    /// counted in [`dropped_total`](crate::TransportStats::dropped_total). Entries
    /// held because the logger has no transport are lost, and their number is
    /// reported on stderr.
    ///
    /// Blocks the calling thread, and like [`flush`](Logger::flush) never returns
    /// on a thread that a worker needs.
    ///
    /// If another call is closing the logger, this waits for that close too,
    /// including one that a transport started. After a
    /// [`close_async`](Logger::close_async) whose future was dropped, for example
    /// by a timeout, it waits for every transport that has a queue, for as long
    /// as a hung transport hangs. A sink added with
    /// [`from_sink`](LoggerTransport::from_sink) whose `close` was pending in that
    /// future stays unclosed, and this does not wait for it.
    ///
    /// It does not wait for a [`remove_transport`](Logger::remove_transport) or
    /// [`configure`](Logger::configure) that another thread is running. Dropping
    /// the last handle does not wait for a close already in progress.
    ///
    /// # Panics
    ///
    /// Panics if it has to wait inside a `futures` executor, such as
    /// `futures::executor::block_on`, which cannot be nested. So do
    /// `remove_transport`, `configure` and dropping the last handle. Await
    /// `close_async` there.
    ///
    /// # From a transport
    ///
    /// Called by a transport or a writer while it delivers an entry, it returns
    /// without waiting: each worker writes what is still queued and closes its
    /// transport afterwards. Dropping the last handle there does the same. Call
    /// `close` once more from a thread that can wait before the process exits.
    ///
    /// A transport that forwards to another logger and owns its last handle must
    /// forward the shutdown too, or closing the outer logger returns before the
    /// inner one has written its entries: its `close` awaits
    /// [`close_async`](Logger::close_async) on the inner logger, and its `flush`
    /// awaits [`flush_async`](Logger::flush_async). It must never await
    /// `close_async` on the logger that feeds it, which waits for this very
    /// transport.
    ///
    /// A [`WriteSink`](crate::WriteSink) whose own writer calls this is not
    /// flushed, because the writer is in use. A writer that does not flush when
    /// it drops loses what it buffers.
    pub fn close(&self) {
        self.core.close();
    }

    /// Async twin of [`close`](Logger::close). Like
    /// [`flush_async`](Logger::flush_async) it does not park the calling thread.
    ///
    /// Dropping the future stops the wait. Transports with a queue still close,
    /// and a sink added with [`from_sink`](LoggerTransport::from_sink) whose
    /// `close` is pending stays unclosed.
    ///
    /// Await it to the end before the last handle drops when the workers run on
    /// the current thread: dropping the last handle of an open logger closes it
    /// synchronously.
    ///
    /// It also waits for a close that another call started, except inside a
    /// transport, where it returns at once if one is in progress.
    pub async fn close_async(&self) {
        self.core.close_async().await;
    }

    /// Ask every queryable transport for past entries matching `options`.
    ///
    /// One result per queryable transport, in registration order. An entry
    /// stored by two transports appears once in each result, and a transport
    /// that fails reports its own error without affecting the others.
    ///
    /// It does not flush first, so an entry still queued for a transport can be
    /// missing from that transport's result. A closed logger asks nothing and
    /// returns an empty list.
    pub async fn query(&self, options: &LogQuery) -> Vec<TransportQueryResult> {
        self.core.query(options).await
    }

    /// Blocking [`query`](Logger::query) for synchronous callers.
    ///
    /// Called by a transport or a writer while it delivers an entry (see
    /// [`is_delivering`](crate::is_delivering)), it asks nothing and returns a
    /// [permanent](TransportError::is_permanent) error per queryable transport. A
    /// transport awaits [`query`](Logger::query) instead.
    ///
    /// # Panics
    ///
    /// Panics if called inside a `futures` executor, such as
    /// `futures::executor::block_on`, which cannot be nested.
    pub fn query_blocking(&self, options: &LogQuery) -> Vec<TransportQueryResult> {
        if is_delivering() {
            return self.core.refuse_query();
        }
        futures::executor::block_on(self.query(options))
    }

    /// Configures a transport and attaches it in one chain. Set any of `with_level`,
    /// `with_format`, `with_overflow_policy` and `with_queue_capacity`, then call
    /// `add`, which returns the [`TransportHandle`].
    ///
    /// Nothing is attached until `add`.
    ///
    /// It takes a transport that accepts [`FormattedEntry`](logform::FormattedEntry),
    /// not a [`LoggerTransport`] such as [`stdout()`](crate::transports::stdout)
    /// returns. For one of those, for a structured or queryable transport, or for an
    /// `on_error` hook, use [`add_transport`](Logger::add_transport).
    pub fn transport<T>(&self, transport: T) -> TransportBuilder<'_>
    where
        T: Transport,
    {
        TransportBuilder {
            logger: self,
            logger_transport: LoggerTransport::new(transport),
        }
    }

    /// Attach a transport.
    ///
    /// A [`LoggerTransport`] can be attached once, its clones included.
    ///
    /// While the logger has no transport it holds the first 1024 entries for
    /// the next one and drops later ones, reporting both on stderr. After
    /// [`close`](Logger::close) nothing is attached and nothing is delivered.
    ///
    /// # Errors
    ///
    /// [`AddTransportError::Closed`] if the logger is closed. A
    /// [`LoggerTransport`] it refuses is not used up: a clone of it can be
    /// attached to another logger. [`AddTransportError::AlreadyAttached`] if
    /// the transport was attached before, even if it has since been removed.
    pub fn add_transport(
        &self,
        transport: impl IntoLoggerTransport,
    ) -> Result<TransportHandle, AddTransportError> {
        self.core.add_transport(transport)
    }

    /// Snapshot of the transport's lifetime counters.
    ///
    /// Returns `None` if no transport is registered under `handle`. Removing the
    /// transport or closing the logger discards the counters, so read them first.
    pub fn transport_stats(&self, handle: TransportHandle) -> Option<TransportStats> {
        self.core.transport_stats(handle)
    }

    /// Subscribe to per-transport backpressure transitions.
    ///
    /// Each call returns a fresh receiver. Dropping the receiver
    /// unsubscribes (the emit path prunes dead senders on its next emit).
    ///
    /// [`Saturated`](BackpressureEvent::Saturated) is sent when an entry finds a
    /// queue full, once for a run of entries that all find it full.
    /// [`Recovered`](BackpressureEvent::Recovered) is sent when a later entry
    /// finds room at once, not when the queue drains: if nothing more is logged,
    /// it never arrives. A queue that stays near capacity can send both for every
    /// entry its worker takes. A sink added with
    /// [`from_sink`](LoggerTransport::from_sink) has no queue and sends neither.
    pub fn subscribe_backpressure(&self) -> fmpsc::UnboundedReceiver<BackpressureEvent> {
        self.core.subscribe_backpressure()
    }

    /// Close one transport and stop sending to it. Returns `false` if `handle`
    /// is not registered. Blocks like [`close`](Logger::close). Called from a
    /// transport it does not wait, and the next `flush` or `close` that can wait
    /// does.
    ///
    /// A `log` running on another thread at the same moment can find the
    /// transport closed. That entry does not reach the transport and is
    /// not counted.
    pub fn remove_transport(&self, handle: TransportHandle) -> bool {
        self.core.remove_transport(handle)
    }

    /// Change the settings that `options` sets and keep the rest.
    ///
    /// A level, format or level table replaces the current one and leaves the
    /// transports running. A transport list replaces the transports: the ones
    /// given to [`transport`](LoggerOptions::transport) and its relatives
    /// become the whole set, and the previous ones close. Closing them blocks
    /// like [`remove_transport`](Logger::remove_transport), and an entry logged
    /// on another thread at the same moment can miss both the old transports and
    /// the new ones.
    ///
    /// A listed clone of a transport this logger is running keeps it running,
    /// with the same worker, queue, handle and stats, so no entry misses it.
    /// Its level and format are those of the listed clone. Its queue capacity,
    /// overflow policy and `on_error` hook stay as they were when it was
    /// attached; a different capacity or policy is reported on stderr.
    ///
    /// A [`LoggerTransport`] otherwise attaches once, its clones included. One
    /// listed twice, attached to another logger or already removed is skipped
    /// and reported, and if that leaves none of a non-empty list, the current
    /// transports stay.
    ///
    /// The change applies to every handle on this logger, children included,
    /// and does nothing once the logger is closed.
    ///
    /// Entries held while there was no transport go to the new ones. Called
    /// from a transport, that does not wait for room either: what a full queue
    /// has no room for is dropped and counted in
    /// [`dropped_total`](crate::TransportStats::dropped_total).
    ///
    /// ```
    /// use winston::{Logger, LoggerOptions};
    ///
    /// let logger = Logger::new(None);
    /// logger.configure(LoggerOptions::new().level("debug"));
    /// assert!(logger.is_level_enabled("debug"));
    /// ```
    pub fn configure(&self, options: LoggerOptions) {
        self.core.configure(options);
    }

    /// Remove and close every transport, keeping the level, format and level
    /// table. Entries logged afterwards are held for the next transport.
    pub fn clear_transports(&self) {
        let none = Vec::<LoggerTransport>::new();
        self.configure(LoggerOptions::new().transports(none));
    }
}

impl Default for Logger {
    fn default() -> Self {
        Logger::new(None)
    }
}

impl std::fmt::Debug for Logger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Logger")
            .field("is_closed", &self.core.is_closed())
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "log-backend")]
use log::{Log, Metadata, Record};

#[cfg(feature = "log-backend")]
fn log_level_str(level: log::Level) -> &'static str {
    match level {
        log::Level::Error => "error",
        log::Level::Warn => "warn",
        log::Level::Info => "info",
        log::Level::Debug => "debug",
        log::Level::Trace => "trace",
    }
}

#[cfg(feature = "log-backend")]
impl Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        self.is_level_enabled(log_level_str(metadata.level()))
    }

    fn log(&self, record: &Record) {
        let level_str = log_level_str(record.level());
        if !self.is_level_enabled(level_str) {
            return;
        }

        // Static keys stay borrowed (zero key allocation); the four common
        // fields fit inline in `Meta` without a heap spill.
        let mut meta = logform::Meta::with_capacity(4);
        meta.insert(
            "timestamp",
            serde_json::Value::String(chrono::Utc::now().to_rfc3339()),
        );
        meta.insert(
            "target",
            serde_json::Value::String(record.target().to_string()),
        );
        if let Some(file) = record.file() {
            meta.insert("file", serde_json::Value::String(file.to_string()));
        }
        if let Some(line) = record.line() {
            meta.insert(
                "line",
                serde_json::Value::Number(serde_json::Number::from(line)),
            );
        }
        if let Some(module_path) = record.module_path() {
            if module_path != record.target() {
                meta.insert(
                    "module_path",
                    serde_json::Value::String(module_path.to_string()),
                );
            }
        }

        #[cfg(feature = "log-backend-kv")]
        {
            let mut kv_visitor = KeyValueCollector::new();
            record.key_values().visit(&mut kv_visitor).ok();
            for (key, value) in kv_visitor.collected {
                meta.insert(key, value);
            }
        }

        let log_info = LogInfo::from_parts(level_str.to_string(), record.args().to_string(), meta);
        self.log_prechecked(log_info);
    }

    fn flush(&self) {
        let _ = self.flush();
    }
}

#[cfg(feature = "log-backend-kv")]
struct KeyValueCollector {
    collected: Vec<(String, serde_json::Value)>,
}

#[cfg(feature = "log-backend-kv")]
impl KeyValueCollector {
    fn new() -> Self {
        Self {
            collected: Vec::new(),
        }
    }
}

#[cfg(feature = "log-backend-kv")]
impl<'kvs> log::kv::Visitor<'kvs> for KeyValueCollector {
    fn visit_pair(
        &mut self,
        key: log::kv::Key<'kvs>,
        value: log::kv::Value<'kvs>,
    ) -> Result<(), log::kv::Error> {
        let json_value = if let Some(s) = value.to_borrowed_str() {
            serde_json::Value::String(s.to_string())
        } else if let Some(i) = value.to_i64() {
            serde_json::Value::Number(serde_json::Number::from(i))
        } else if let Some(u) = value.to_u64() {
            serde_json::Value::Number(serde_json::Number::from(u))
        } else if let Some(f) = value.to_f64() {
            serde_json::Number::from_f64(f)
                .map(serde_json::Value::Number)
                .unwrap_or_else(|| serde_json::Value::String(f.to_string()))
        } else {
            serde_json::Value::String(format!("{}", value))
        };
        self.collected.push((key.as_str().to_string(), json_value));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{logger_options::LoggerOptions, test_support::finishes};
    use futures::StreamExt;
    use logform::{FinalizeExt, FormattedEntry};
    use std::sync::{Arc, Mutex};
    use winston_transport::{DynQueryHandle, DynQuerySource, QuerySource, TransportResult};

    /// Test transport: collects writes into a shared `Vec`. Cloning shares the
    /// underlying `Arc<Mutex<Vec<LogInfo>>>` so the test thread keeps a handle
    /// to inspect what got written, even after the Logger consumes the
    /// transport into its WritableStream.
    #[derive(Clone)]
    struct TestTransport {
        logs: Arc<Mutex<Vec<LogInfo>>>,
    }

    impl TestTransport {
        fn new() -> Self {
            Self {
                logs: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn get_logs(&self) -> Vec<LogInfo> {
            self.logs.lock().unwrap().clone()
        }
    }

    impl Transport for TestTransport {
        const MEDIUM: winston_transport::Medium = winston_transport::Medium::Local;

        async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
            self.logs.lock().unwrap().push(entry.info);
            Ok(())
        }
    }

    impl winston_transport::Queryable for TestTransport {
        fn query_handle(&self) -> Box<dyn DynQueryHandle> {
            Box::new(TestQueryHandle {
                logs: Arc::clone(&self.logs),
            })
        }
    }

    struct TestQueryHandle {
        logs: Arc<Mutex<Vec<LogInfo>>>,
    }

    impl DynQueryHandle for TestQueryHandle {
        fn query(&self, _options: &LogQuery) -> TransportResult<Box<dyn DynQuerySource>> {
            let snapshot = self.logs.lock().unwrap().clone();
            Ok(Box::new(VecSource {
                entries: snapshot.into_iter(),
            }))
        }

        fn query_sync(&self, _options: &LogQuery) -> Option<Vec<LogInfo>> {
            Some(self.logs.lock().unwrap().clone())
        }
    }

    struct VecSource {
        entries: std::vec::IntoIter<LogInfo>,
    }

    impl QuerySource for VecSource {
        async fn next(&mut self) -> TransportResult<Option<LogInfo>> {
            Ok(self.entries.next())
        }
    }

    #[test]
    fn test_logger_creation_with_default_options() {
        let logger = Logger::new(None);
        assert!(logger.is_level_enabled("info"));
    }

    #[test]
    fn test_logger_creation_with_custom_options() {
        let options = LoggerOptions::new().level("debug");
        let logger = Logger::new(Some(options));
        let state = logger.core.routing();
        assert_eq!(state.global_level.as_deref(), Some("debug"));
    }

    #[test]
    fn test_add_transport() {
        finishes(|| {
            let logger = Logger::new(None);
            let transport = TestTransport::new();

            let handle = logger.add_transport(transport).unwrap();

            {
                let state = logger.core.routing();
                assert_eq!(state.routes.len(), 1);
            }

            assert!(logger.remove_transport(handle));
        });
    }

    #[test]
    fn test_add_multiple_transports() {
        finishes(|| {
            let logger = Logger::new(None);

            let handle1 = logger.add_transport(TestTransport::new()).unwrap();
            let handle2 = logger.add_transport(TestTransport::new()).unwrap();

            let state = logger.core.routing();
            assert_eq!(state.routes.len(), 2);
            assert_ne!(handle1, handle2);
        });
    }

    #[test]
    fn test_remove_transport() {
        finishes(|| {
            let logger = Logger::new(None);
            let handle = logger.add_transport(TestTransport::new()).unwrap();

            assert!(logger.remove_transport(handle));

            let state = logger.core.routing();
            assert!(state.routes.is_empty());
        });
    }

    #[test]
    fn test_remove_nonexistent_transport() {
        let logger = Logger::new(None);
        let fake_handle = TransportHandle(9999);
        assert!(!logger.remove_transport(fake_handle));
    }

    #[test]
    fn test_remove_transport_twice() {
        finishes(|| {
            let logger = Logger::new(None);
            let handle = logger.add_transport(TestTransport::new()).unwrap();

            assert!(logger.remove_transport(handle));
            assert!(!logger.remove_transport(handle));
        });
    }

    // --- Two-pass format composition (ADR 0008) ---

    /// A transform that stamps `meta[key] = value`, to observe composition.
    struct Stamp(&'static str, &'static str);
    impl logform::Format<LogInfo> for Stamp {
        type Out = LogInfo;
        fn transform(&self, mut info: LogInfo) -> Option<LogInfo> {
            info.meta.insert(self.0, serde_json::Value::from(self.1));
            Some(info)
        }
    }

    /// A transform that counts how many times it runs, to observe Layer 1.
    struct CountingTransform(Arc<std::sync::atomic::AtomicU64>);
    impl logform::Format<LogInfo> for CountingTransform {
        type Out = LogInfo;
        fn transform(&self, info: LogInfo) -> Option<LogInfo> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Some(info)
        }
    }

    /// A sink that captures the whole `FormattedEntry` (info + rendered), so a
    /// test can assert on `rendered`, which `TestTransport` discards.
    type Captured = (LogInfo, Option<String>);

    struct CapturingSink {
        entries: Arc<Mutex<Vec<Captured>>>,
    }
    impl Transport for CapturingSink {
        const MEDIUM: winston_transport::Medium = winston_transport::Medium::Local;

        async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
            self.entries
                .lock()
                .unwrap()
                .push((entry.info, entry.rendered));
            Ok(())
        }
    }

    #[test]
    fn test_global_transform_composes_into_transport_format() {
        finishes(|| {
            // Compose, not replace: a transport with its own format still receives
            // the global transform's effect.
            let transport = TestTransport::new();
            let lt = LoggerTransport::new(transport.clone())
                .with_format(Stamp("t", "transport").into_pipeline());
            let logger = Logger::builder()
                .format(Stamp("g", "global").into_pipeline())
                .transport(lt)
                .build();

            logger.log(LogInfo::new("info", "hello"));
            logger.flush().unwrap();

            let logs = transport.get_logs();
            assert_eq!(logs.len(), 1);
            assert_eq!(
                logs[0].meta.get("g").and_then(|v| v.as_str()),
                Some("global")
            );
            assert_eq!(
                logs[0].meta.get("t").and_then(|v| v.as_str()),
                Some("transport")
            );
        });
    }

    struct Relevel(&'static str);
    impl logform::Format<LogInfo> for Relevel {
        type Out = LogInfo;
        fn transform(&self, mut info: LogInfo) -> Option<LogInfo> {
            info.level = self.0.to_string();
            Some(info)
        }
    }

    #[test]
    fn test_level_gate_reads_the_level_before_global_transforms() {
        finishes(|| {
            let transport = TestTransport::new();
            let logger = Logger::builder()
                .level("info")
                .format(Relevel("debug").into_pipeline())
                .transport(transport.clone())
                .build();

            logger.log(LogInfo::new("error", "hello"));
            logger.flush().unwrap();

            let logs = transport.get_logs();
            assert_eq!(logs.len(), 1);
            assert_eq!(logs[0].level, "debug");
        });
    }

    #[test]
    fn test_global_transform_runs_once_across_transports() {
        finishes(|| {
            // Layer 1 dedup: the global transform runs once per log(), not once per
            // transport — so a non-deterministic global transform stays consistent.
            let counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let t1 = TestTransport::new();
            let t2 = TestTransport::new();
            let logger = Logger::builder()
                .format(CountingTransform(counter.clone()).into_pipeline())
                .transport(t1.clone())
                .transport(t2.clone())
                .build();

            logger.log(LogInfo::new("info", "hello"));
            logger.flush().unwrap();

            assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(t1.get_logs().len(), 1);
            assert_eq!(t2.get_logs().len(), 1);
        });
    }

    #[test]
    fn test_transforms_only_transport_keeps_global_transforms_drops_global_finalizer() {
        finishes(|| {
            // The structured-sink rule (the ⚠ cell): a transforms-only transport
            // format over a global WITH a finalizer keeps the global transforms but
            // drops the global finalizer (transport-authoritative), so `rendered` is
            // None.
            let captured = Arc::new(Mutex::new(Vec::new()));
            let lt = LoggerTransport::new(CapturingSink {
                entries: captured.clone(),
            })
            .with_format(Stamp("t", "transport").into_pipeline());
            let logger = Logger::builder()
                .format(Stamp("g", "global").finalize(logform::json()))
                .transport(lt)
                .build();

            logger.log(LogInfo::new("info", "hello"));
            logger.flush().unwrap();

            let entries = captured.lock().unwrap();
            assert_eq!(entries.len(), 1);
            let (info, rendered) = &entries[0];
            assert_eq!(info.meta.get("g").and_then(|v| v.as_str()), Some("global"));
            assert_eq!(
                info.meta.get("t").and_then(|v| v.as_str()),
                Some("transport")
            );
            assert!(
                rendered.is_none(),
                "structured-sink rule: the global finalizer must be dropped"
            );
        });
    }

    #[test]
    fn test_pooled_spawner_delivers_across_transports() {
        finishes(|| {
            // A logger on the bounded-pool spawner still fans out to every transport.
            let t1 = TestTransport::new();
            let t2 = TestTransport::new();
            let opts = LoggerOptions::new()
                .transport(t1.clone())
                .transport(t2.clone());
            let logger = Logger::new_with_spawner(Some(opts), crate::pooled_spawner(2));

            logger.log(LogInfo::new("info", "pooled"));
            logger.flush().unwrap();

            assert_eq!(t1.get_logs().len(), 1);
            assert_eq!(t2.get_logs().len(), 1);
        });
    }

    #[test]
    fn test_transport_builder() {
        finishes(|| {
            let logger = Logger::new(None);
            let transport = TestTransport::new();

            let handle = logger
                .transport(transport.clone())
                .with_level("error")
                .add()
                .unwrap();

            logger.log(LogInfo::new("info", "Should be filtered"));
            logger.log(LogInfo::new("error", "Should pass"));
            logger.flush().unwrap();

            let logs = transport.get_logs();
            assert_eq!(logs.len(), 1);
            assert_eq!(logs[0].level, "error");

            assert!(logger.remove_transport(handle));
        });
    }

    #[test]
    fn test_level_filtering_blocks_lower_severity() {
        finishes(|| {
            let logger = Logger::new(Some(LoggerOptions::new().level("warn")));
            let transport = TestTransport::new();
            logger.add_transport(transport.clone()).unwrap();

            logger.log(LogInfo::new("info", "Should be filtered"));
            logger.log(LogInfo::new("debug", "Should be filtered"));
            logger.log(LogInfo::new("warn", "Should pass"));
            logger.log(LogInfo::new("error", "Should pass"));
            logger.flush().unwrap();

            let logs = transport.get_logs();
            assert_eq!(logs.len(), 2);
            assert_eq!(logs[0].level, "warn");
            assert_eq!(logs[1].level, "error");
        });
    }

    #[test]
    fn test_level_filtering_with_trace() {
        finishes(|| {
            let logger = Logger::new(Some(LoggerOptions::new().level("trace")));
            let transport = TestTransport::new();
            logger.add_transport(transport.clone()).unwrap();

            logger.log(LogInfo::new("trace", "Should pass"));
            logger.log(LogInfo::new("debug", "Should pass"));
            logger.log(LogInfo::new("info", "Should pass"));
            logger.flush().unwrap();

            let logs = transport.get_logs();
            assert_eq!(logs.len(), 3);
        });
    }

    #[test]
    fn test_transport_specific_level() {
        finishes(|| {
            let logger = Logger::new(Some(
                LoggerOptions::new()
                    .level("trace")
                    .format(logform::passthrough().into_pipeline()),
            ));

            let transport = TestTransport::new();
            let _handle = logger
                .transport(transport.clone())
                .with_level("error")
                .add()
                .unwrap();

            logger.log(LogInfo::new("info", "Filtered by transport"));
            logger.log(LogInfo::new("error", "Passes transport filter"));
            logger.flush().unwrap();

            let logs = transport.get_logs();
            assert_eq!(logs.len(), 1);
            assert_eq!(logs[0].level, "error");
            assert_eq!(logs[0].message, "Passes transport filter");
        });
    }

    #[test]
    fn test_log_after_close_is_discarded_not_buffered() {
        finishes(|| {
            let logger = Logger::new(None);
            logger.add_transport(TestTransport::new()).unwrap();
            logger.close();

            logger.log(LogInfo::new("info", "after close"));
            logger.log_prechecked(LogInfo::new("info", "after close, unfiltered"));

            assert_eq!(
                logger.core.hold.len(),
                0,
                "entries logged after close accumulate in the no-transport buffer"
            );
        });
    }

    #[test]
    fn test_prefilter_admits_level_for_transport_without_level() {
        finishes(|| {
            // A transport without its own level follows the logger's, even when a
            // sibling transport is restricted to `error`.
            let logger = Logger::new(None);
            let restricted = TestTransport::new();
            let open = TestTransport::new();
            logger
                .transport(restricted.clone())
                .with_level("error")
                .add()
                .unwrap();
            logger.add_transport(open.clone()).unwrap();

            logger.log(LogInfo::new("info", "hello"));
            logger.flush().unwrap();

            assert_eq!(restricted.get_logs().len(), 0);
            assert_eq!(
                open.get_logs().len(),
                1,
                "pre-filter rejected an entry the level-less transport accepts"
            );
        });
    }

    #[test]
    fn test_configure_updates_level() {
        finishes(|| {
            let logger = Logger::new(Some(LoggerOptions::new().level("error")));
            let transport = TestTransport::new();
            logger.add_transport(transport.clone()).unwrap();

            logger.log(LogInfo::new("warn", "Should be filtered"));
            logger.flush().unwrap();
            assert_eq!(transport.get_logs().len(), 0);

            logger.configure(LoggerOptions::new().level("debug"));

            logger.log(LogInfo::new("warn", "Should pass now"));
            logger.flush().unwrap();
            assert_eq!(transport.get_logs().len(), 1);
        });
    }

    #[test]
    fn test_configure_clears_transports() {
        finishes(|| {
            let logger = Logger::new(None);
            logger.add_transport(TestTransport::new()).unwrap();

            let state = logger.core.routing();
            assert_eq!(state.routes.len(), 1);
            drop(state);

            logger.configure(LoggerOptions::new());
            assert_eq!(logger.core.routing().routes.len(), 1);

            logger.clear_transports();
            assert!(logger.core.routing().routes.is_empty());
        });
    }

    #[test]
    fn test_configure_without_transports_keeps_them() {
        finishes(|| {
            let logger = Logger::new(Some(LoggerOptions::new().level("info")));
            let transport = TestTransport::new();
            logger.add_transport(transport.clone()).unwrap();

            logger.log(LogInfo::new("info", "before configure"));
            logger.flush().unwrap();
            assert_eq!(transport.get_logs().len(), 1);

            // No transports set: the live one stays and only the level changes.
            logger.configure(LoggerOptions::new().level("warn"));

            // "info" should now be filtered by the new level.
            logger.log(LogInfo::new("info", "filtered after configure"));
            logger.log(LogInfo::new("warn", "passes after configure"));
            logger.flush().unwrap();

            let logs = transport.get_logs();
            assert_eq!(
                logs.len(),
                2,
                "transport should still be live and received warn"
            );
            assert_eq!(logs[1].level, "warn");
        });
    }

    #[test]
    fn test_flush_returns_ok() {
        let logger = Logger::new(None);
        assert!(logger.flush().is_ok());
    }

    #[test]
    fn test_flush_with_transport() {
        finishes(|| {
            let logger = Logger::new(None);
            let transport = TestTransport::new();
            logger.add_transport(transport.clone()).unwrap();

            logger.log(LogInfo::new("info", "Test"));
            assert!(logger.flush().is_ok());
            assert_eq!(transport.get_logs().len(), 1);
        });
    }

    #[test]
    fn test_close_flushes_logs() {
        finishes(|| {
            let logger = Logger::new(None);
            let transport = TestTransport::new();
            logger.add_transport(transport.clone()).unwrap();

            logger.log(LogInfo::new("info", "Test"));
            logger.close();

            assert_eq!(transport.get_logs().len(), 1);
        });
    }

    #[test]
    fn test_buffering_without_transports() {
        let logger = Logger::new(None);

        logger.log(LogInfo::new("info", "Buffered message"));

        logger.flush().unwrap();

        assert_eq!(logger.core.hold.len(), 1);
    }

    #[test]
    fn test_buffer_processed_when_transport_added() {
        finishes(|| {
            let logger = Logger::builder()
                .format(logform::passthrough().into_pipeline())
                .build();

            logger.log(LogInfo::new("info", "Buffered"));
            logger.flush().unwrap();

            assert_eq!(logger.core.hold.len(), 1);

            let transport = TestTransport::new();
            logger.add_transport(transport.clone()).unwrap();

            logger.log(LogInfo::new("info", "Direct"));
            logger.flush().unwrap();

            let logs = transport.get_logs();
            assert_eq!(logs.len(), 2);
            assert_eq!(logs[0].message, "Buffered");
            assert_eq!(logs[1].message, "Direct");
        });
    }

    #[test]
    fn test_query_returns_results() {
        finishes(|| {
            let logger = Logger::new(None);
            let transport = TestTransport::new();
            logger
                .add_transport(crate::LoggerTransport::queryable(transport))
                .unwrap();

            logger.log(LogInfo::new("info", "Test message"));
            logger.flush().unwrap();

            let query = LogQuery::new();
            let results = futures::executor::block_on(logger.query(&query));
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].result.as_ref().unwrap().len(), 1);
        });
    }

    #[test]
    fn test_compute_min_severity() {
        let logger = Logger::new(Some(LoggerOptions::new().level("warn")));
        assert!(logger.is_level_enabled("warn"));
        assert!(logger.is_level_enabled("error"));
        assert!(!logger.is_level_enabled("info"));
    }

    #[test]
    fn test_multiple_handles_different_transports() {
        finishes(|| {
            let logger = Logger::new(None);

            let transport1 = TestTransport::new();
            let transport2 = TestTransport::new();

            let handle1 = logger.add_transport(transport1.clone()).unwrap();
            let handle2 = logger.add_transport(transport2.clone()).unwrap();

            logger.log(LogInfo::new("info", "Test"));
            logger.flush().unwrap();

            assert_eq!(transport1.get_logs().len(), 1);
            assert_eq!(transport2.get_logs().len(), 1);

            assert!(logger.remove_transport(handle1));

            logger.log(LogInfo::new("info", "Test2"));
            logger.flush().unwrap();

            assert_eq!(transport1.get_logs().len(), 1);
            assert_eq!(transport2.get_logs().len(), 2);

            assert!(logger.remove_transport(handle2));
        });
    }

    #[test]
    fn test_transport_accepts_raw_transport() {
        finishes(|| {
            let logger = Logger::builder().transport(TestTransport::new()).build();
            let state = logger.core.routing();
            assert_eq!(state.routes.len(), 1);
        });
    }

    #[test]
    fn test_transport_accepts_preconfigured_logger_transport() {
        finishes(|| {
            let transport = TestTransport::new();

            let configured = LoggerTransport::new(transport.clone())
                .with_level("error".to_owned())
                .with_format(logform::passthrough().into_pipeline());

            let logger = Logger::builder().transport(configured).build();

            logger.log(LogInfo::new("info", "Should be filtered"));
            logger.log(LogInfo::new("error", "Should pass"));
            logger.flush().unwrap();

            let logs = transport.get_logs();
            assert_eq!(logs.len(), 1);
            assert_eq!(logs[0].level, "error");
            assert_eq!(logs[0].message, "Should pass");
        });
    }

    #[test]
    fn test_add_transport_with_raw_transport() {
        finishes(|| {
            let logger = Logger::new(None);
            let transport = TestTransport::new();

            let handle = logger.add_transport(transport.clone()).unwrap();

            {
                let state = logger.core.routing();
                assert_eq!(state.routes.len(), 1);
            }

            logger.log(LogInfo::new("info", "Test"));
            logger.flush().unwrap();

            assert_eq!(transport.get_logs().len(), 1);
            assert!(logger.remove_transport(handle));
        });
    }

    #[test]
    fn test_add_transport_with_preconfigured_logger_transport() {
        finishes(|| {
            let logger = Logger::new(None);
            let transport = TestTransport::new();

            let configured = LoggerTransport::new(transport.clone()).with_level("error".to_owned());
            let handle = logger.add_transport(configured).unwrap();

            logger.log(LogInfo::new("info", "Should be filtered"));
            logger.log(LogInfo::new("error", "Should pass"));
            logger.flush().unwrap();

            let logs = transport.get_logs();
            assert_eq!(logs.len(), 1);
            assert_eq!(logs[0].level, "error");

            assert!(logger.remove_transport(handle));
        });
    }

    #[test]
    fn test_builder_transports_accepts_iterable() {
        finishes(|| {
            let logger = Logger::builder()
                .transports(vec![TestTransport::new(), TestTransport::new()])
                .build();

            let state = logger.core.routing();
            assert_eq!(state.routes.len(), 2);
        });
    }

    /// Verifies query aggregates entries across multiple registered transports.
    #[test]
    fn test_query_aggregates_multiple_transports() {
        finishes(|| {
            let logger = Logger::new(None);
            let t1 = TestTransport::new();
            let t2 = TestTransport::new();
            logger
                .add_transport(crate::LoggerTransport::queryable(t1.clone()))
                .unwrap();
            logger
                .add_transport(crate::LoggerTransport::queryable(t2.clone()))
                .unwrap();

            logger.log(LogInfo::new("info", "first"));
            logger.log(LogInfo::new("info", "second"));
            logger.flush().unwrap();

            let results = futures::executor::block_on(logger.query(&LogQuery::new()))
                .into_iter()
                .flat_map(|r| r.result.unwrap())
                .collect::<Vec<_>>();
            // Each transport saw both entries; query drains both sources.
            assert_eq!(results.len(), 4);
        });
    }

    #[test]
    fn test_transport_stats_counts_dispatched() {
        finishes(|| {
            let logger = Logger::new(None);
            let handle = logger.add_transport(TestTransport::new()).unwrap();

            for i in 0..5 {
                logger.log(LogInfo::new("info", format!("msg {}", i)));
            }
            logger.flush().unwrap();

            let stats = logger.transport_stats(handle).expect("stats present");
            assert_eq!(stats.dispatched_total, 5);
            assert_eq!(stats.dropped_total, 0);
        });
    }

    #[test]
    fn test_transport_stats_for_unknown_handle_is_none() {
        let logger = Logger::new(None);
        let fake = TransportHandle(99_999);
        assert!(logger.transport_stats(fake).is_none());
    }

    /// A transport that takes its write-completion permits from a
    /// channel — sustains backpressure across many writes (not just the
    /// first), unlike a single-shot oneshot gate. The test drives the
    /// rate by sending permits.
    struct PermittedTransport {
        permits: futures::channel::mpsc::UnboundedReceiver<()>,
    }

    impl Transport for PermittedTransport {
        const MEDIUM: winston_transport::Medium = winston_transport::Medium::Local;

        async fn log(&mut self, _entry: FormattedEntry) -> TransportResult<()> {
            let _ = self.permits.next().await;
            Ok(())
        }
    }

    /// RAII: closes the permit channel on drop by sending enough permits
    /// to drain whatever is in flight, so logger Drop's `close → flush`
    /// can complete even when an assertion panics mid-test.
    struct PermitGuard(futures::channel::mpsc::UnboundedSender<()>);
    impl Drop for PermitGuard {
        fn drop(&mut self) {
            for _ in 0..4096 {
                if self.0.unbounded_send(()).is_err() {
                    break;
                }
            }
        }
    }

    #[test]
    fn test_subscribe_backpressure_emits_saturated_then_recovered() {
        finishes(|| {
            let (permit_tx, permits) = futures::channel::mpsc::unbounded::<()>();
            let transport = PermittedTransport { permits };

            let lt = LoggerTransport::new(transport)
                .with_queue_capacity(4)
                .with_overflow_policy(OverflowPolicy::Block);
            let logger = Logger::builder().transport(lt).build();
            let lt_handle = logger.core.routing().routes[0].handle;

            // PermitGuard declared after logger → drops first on panic/exit,
            // unblocking the sink so logger Drop's close completes.
            let _permit_guard = PermitGuard(permit_tx.clone());

            let mut events = logger.subscribe_backpressure();

            // Block-policy with sustained slow sink: producer parks once the
            // mailbox fills. Run logs in a worker thread so the test can keep
            // observing.
            let logger_for_producer = Arc::new(logger);
            let worker_logger = Arc::clone(&logger_for_producer);
            let producer = std::thread::spawn(move || {
                for i in 0..256 {
                    worker_logger
                        .as_ref()
                        .log(LogInfo::new("info", format!("msg {}", i)));
                }
            });
            std::thread::sleep(std::time::Duration::from_millis(200));

            let mut after_fill = Vec::new();
            while let Ok(Some(ev)) = events.try_next() {
                after_fill.push(ev);
            }
            let stats = logger_for_producer.transport_stats(lt_handle);
            assert!(
                after_fill
                    .iter()
                    .any(|e| matches!(e, BackpressureEvent::Saturated { .. })),
                "expected Saturated; events={:?} stats={:?}",
                after_fill,
                stats
            );

            // Recovery phase: send enough permits to drain everything, then
            // give the pipeline time to flush.
            for _ in 0..512 {
                let _ = permit_tx.unbounded_send(());
            }
            let _ = producer.join();
            std::thread::sleep(std::time::Duration::from_millis(200));

            let mut after_recovery = Vec::new();
            while let Ok(Some(ev)) = events.try_next() {
                after_recovery.push(ev);
            }
            assert!(
                after_recovery
                    .iter()
                    .any(|e| matches!(e, BackpressureEvent::Recovered { .. })),
                "expected Recovered; events={:?}",
                after_recovery
            );
        });
    }

    #[test]
    fn test_subscribe_backpressure_multi_subscriber() {
        let logger = Logger::new(None);
        let _r1 = logger.subscribe_backpressure();
        let _r2 = logger.subscribe_backpressure();
        assert_eq!(logger.core.event_senders.lock().unwrap().len(), 2);
    }

    #[test]
    fn test_dispatch_block_slot_does_not_gate_other_slots() {
        finishes(|| {
            // Two slots: A is Block (slow sink, mailbox cap 1) — it WILL block
            // the caller once its mailbox is full. B is a fast TestTransport.
            // The water-flows-to-all-pipes contract: B should keep receiving
            // entries even while A is causing the caller to wait.
            let (a_permit_tx, a_permits) = futures::channel::mpsc::unbounded::<()>();
            let slow = PermittedTransport { permits: a_permits };
            let fast = TestTransport::new();

            let a_lt = LoggerTransport::new(slow)
                .with_queue_capacity(1)
                .with_overflow_policy(OverflowPolicy::Block);
            let b_lt = LoggerTransport::new(fast.clone())
                .with_queue_capacity(64)
                .with_overflow_policy(OverflowPolicy::DropNewest);
            let logger = Logger::builder().transport(a_lt).transport(b_lt).build();
            let _permit_guard = PermitGuard(a_permit_tx.clone());

            // Fire log calls from a worker thread; B gets inspected from main
            // while A is saturated.
            let logger_for_producer = Arc::new(logger);
            let worker_logger = Arc::clone(&logger_for_producer);
            let producer = std::thread::spawn(move || {
                for i in 0..8 {
                    worker_logger
                        .as_ref()
                        .log(LogInfo::new("info", format!("msg-{}", i)));
                }
            });

            // Give the producer time to run. With sequential dispatch (the
            // pre-fix behaviour) the producer would block on the very first
            // entry's push_blocking to slot A and B would see 0 entries.
            // With two-phase dispatch, B receives every entry the producer
            // makes it past phase 1 for — at least the first few, before A
            // saturates and starts blocking phase 2.
            std::thread::sleep(std::time::Duration::from_millis(150));

            // Fast slot (B, DropNewest, cap 64) must have seen entries
            // independent of A's blocking. We require at least 2 to prove the
            // gating is not happening (any number > 0 would technically prove
            // it, but >= 2 rules out "saw the very first entry then waited").
            let seen_b = fast.get_logs();
            assert!(
                seen_b.len() >= 2,
                "fast slot should have received multiple entries while \
             Block-slot A was saturated; got {} entries",
                seen_b.len()
            );

            // Release A's permits so the producer can drain and exit.
            for _ in 0..32 {
                let _ = a_permit_tx.unbounded_send(());
            }
            let _ = producer.join();
        });
    }

    #[cfg(feature = "async-log")]
    #[test]
    fn test_log_async_delivers_through_block_slot() {
        finishes(|| {
            let transport = TestTransport::new();
            let lt = LoggerTransport::new(transport.clone())
                .with_queue_capacity(4)
                .with_overflow_policy(OverflowPolicy::Block);
            let logger = Logger::builder().transport(lt).build();

            // Cap 4, 3 entries: every push succeeds in phase 1, exercising the
            // async dispatch composition end to end (the await path is covered by
            // the saturation test below and the mailbox unit tests).
            futures::executor::block_on(async {
                logger.log_async(LogInfo::new("info", "a")).await;
                logger.log_async(LogInfo::new("info", "b")).await;
                logger.log_async(LogInfo::new("info", "c")).await;
            });
            // flush() is sync (its own block_on) — call it outside the block_on.
            logger.flush().unwrap();

            let msgs: Vec<String> = transport
                .get_logs()
                .into_iter()
                .map(|l| l.message)
                .collect();
            assert_eq!(msgs, vec!["a", "b", "c"]);
        });
    }

    #[cfg(feature = "async-log")]
    #[test]
    fn test_log_async_yields_under_saturated_block_slot() {
        finishes(|| {
            // A gated sink stalls until permitted, so a cap-1 Block mailbox
            // saturates. The 200 entries are well past the mailbox + WritableStream
            // buffering, so saturation is real — a handful of entries would be
            // absorbed without ever blocking. If log_async parked the block_on thread
            // (as sync log() does), `unblock` could never run to grant permits, the
            // pump could never drain, and this would deadlock. It completing proves
            // log_async yields the task instead: `unblock` runs, the pump drains, and
            // the cross-thread wake fires.
            struct GatedRecorder {
                permits: futures::channel::mpsc::UnboundedReceiver<()>,
                logs: Arc<Mutex<Vec<String>>>,
            }
            impl Transport for GatedRecorder {
                const MEDIUM: winston_transport::Medium = winston_transport::Medium::Local;

                async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
                    let _ = self.permits.next().await;
                    self.logs.lock().unwrap().push(entry.info.message.clone());
                    Ok(())
                }
            }

            let (permit_tx, permits) = futures::channel::mpsc::unbounded::<()>();
            let logs = Arc::new(Mutex::new(Vec::<String>::new()));
            let transport = GatedRecorder {
                permits,
                logs: Arc::clone(&logs),
            };
            let lt = LoggerTransport::new(transport)
                .with_queue_capacity(1)
                .with_overflow_policy(OverflowPolicy::Block);
            let logger = Logger::builder().transport(lt).build();

            futures::executor::block_on(async {
                let produce = async {
                    for i in 0..200 {
                        logger
                            .log_async(LogInfo::new("info", format!("m{i}")))
                            .await;
                    }
                };
                // One permit per entry: enough for all 200 sink writes, whenever they
                // happen. Granting them lets the stalled sink drain, freeing mailbox
                // room and waking the awaiting sends.
                let unblock = async {
                    for _ in 0..200 {
                        let _ = permit_tx.unbounded_send(());
                    }
                };
                futures::join!(produce, unblock);
            });

            logger.flush().unwrap();

            let mut got = logs.lock().unwrap().clone();
            got.sort();
            got.dedup();
            assert_eq!(got.len(), 200, "all 200 lines delivered exactly once");
        });
    }

    #[test]
    fn a_flush_overtaken_by_a_close_waits_for_the_transport_to_close() {
        overtaken_by_a_close(|logger| logger.flush().unwrap());
    }

    #[test]
    fn a_flush_async_overtaken_by_a_close_waits_for_the_transport_to_close() {
        overtaken_by_a_close(|logger| futures::executor::block_on(logger.flush_async()));
    }

    /// `flush` has read the routes and not yet the closes in progress when the
    /// route closes. The held lock keeps it there.
    fn overtaken_by_a_close(flush: fn(&Logger)) {
        struct SlowClose(Arc<AtomicBool>);
        impl Transport for SlowClose {
            const MEDIUM: winston_transport::Medium = winston_transport::Medium::Local;

            async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
                Ok(())
            }

            async fn close(self) -> TransportResult<()> {
                std::thread::sleep(std::time::Duration::from_millis(100));
                self.0.store(true, Ordering::SeqCst);
                Ok(())
            }
        }

        finishes(move || {
            let closed = Arc::new(AtomicBool::new(false));
            let logger = Logger::builder()
                .transport(SlowClose(Arc::clone(&closed)))
                .build();
            let core = &logger.core;
            let mut closing = core.closing.lock();
            let flusher = std::thread::spawn({
                let logger = logger.clone();
                move || {
                    flush(&logger);
                    closed.load(Ordering::SeqCst)
                }
            });
            std::thread::sleep(std::time::Duration::from_millis(100));

            // What a worker's `close` does, minus the lock.
            let routing = core.routing.load_full();
            let retired = Retired::new(routing.routes.clone());
            closing.extend_from_slice(retired.closing());
            core.is_closed.store(true, Ordering::Release);
            core.routing
                .store(Arc::new(routing.with_routes(Vec::new())));
            drop((routing, retired));
            drop(closing);

            assert!(flusher.join().unwrap());
        });
    }

    #[cfg(feature = "async-log")]
    #[test]
    fn test_log_async_cancellation_counts_and_does_not_enqueue() {
        finishes(|| {
            // A gated sink never drains during the test body, so a cap-1 Block
            // mailbox saturates and further log_async futures park. Polling each
            // once, then dropping the parked ones, must count each as a cancellation
            // — and the entries it counted must never reach the sink.
            use std::future::Future;
            use std::task::{Context, Poll};

            struct GatedSink {
                permits: futures::channel::mpsc::UnboundedReceiver<()>,
                logs: Arc<Mutex<Vec<String>>>,
            }
            impl Transport for GatedSink {
                const MEDIUM: winston_transport::Medium = winston_transport::Medium::Local;

                async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
                    let _ = self.permits.next().await;
                    self.logs.lock().unwrap().push(entry.info.message.clone());
                    Ok(())
                }
            }

            let (permit_tx, permits) = futures::channel::mpsc::unbounded::<()>();
            let logs = Arc::new(Mutex::new(Vec::<String>::new()));
            let lt = LoggerTransport::new(GatedSink {
                permits,
                logs: Arc::clone(&logs),
            })
            .with_queue_capacity(1)
            .with_overflow_policy(OverflowPolicy::Block);
            let logger = Logger::new(None);
            let handle = logger.add_transport(lt).unwrap();
            // Drops before `logger`, so a failed assertion opens the gate and the
            // close on unwinding finishes.
            let permit_tx = permit_tx;

            let waker = futures::task::noop_waker();
            let mut cx = Context::from_waker(&waker);

            // A cap-1 Block mailbox + gated sink absorbs only a handful, so the vast
            // majority of these park on their phase-2 send.
            let futs: Vec<_> = (0..40)
                .map(|i| Box::pin(logger.log_async(LogInfo::new("info", format!("m{i}")))))
                .collect();

            let mut parked = Vec::new();
            for mut f in futs {
                match f.as_mut().poll(&mut cx) {
                    Poll::Ready(()) => {}            // enqueued
                    Poll::Pending => parked.push(f), // backpressured
                }
            }
            assert!(!parked.is_empty(), "some log_async should be backpressured");
            let cancelled = parked.len() as u64;
            drop(parked); // cancel the parked futures mid-await

            let stats = logger.transport_stats(handle).expect("stats present");
            // Each cancelled future is counted exactly once.
            assert_eq!(stats.cancelled_total, cancelled);
            // Every entry either dispatched or was cancelled — none lost or
            // double-counted; cancellations are not policy drops.
            assert_eq!(stats.dispatched_total + stats.cancelled_total, 40);
            assert_eq!(stats.dropped_total, 0);

            // Unblock the sink and flush: only the dispatched entries reach it —
            // the cancelled ones were never enqueued.
            for _ in 0..100 {
                let _ = permit_tx.unbounded_send(());
            }
            logger.flush().unwrap();
            assert_eq!(logs.lock().unwrap().len() as u64, stats.dispatched_total);
        });
    }

    #[cfg(feature = "async-log")]
    #[test]
    fn test_log_async_macro_delivers() {
        finishes(|| {
            let transport = TestTransport::new();
            let logger = Logger::builder().transport(transport.clone()).build();
            futures::executor::block_on(async {
                crate::log_async!(logger, info, "via macro").await;
                crate::log_async!(logger, warn, "with meta", key = "val").await;
            });
            logger.flush().unwrap();

            let logs = transport.get_logs();
            assert_eq!(logs.len(), 2);
            assert_eq!(logs[0].message, "via macro");
            assert_eq!(logs[1].message, "with meta");
            assert_eq!(
                logs[1].meta.get("key").and_then(|v| v.as_str()),
                Some("val")
            );
        });
    }

    // Generate `info_async!` to exercise the create_async_level_macros! generator.
    #[cfg(feature = "async-log")]
    crate::create_async_level_macros!(info);

    #[cfg(feature = "async-log")]
    #[test]
    fn test_create_async_level_macros_generates_working_macro() {
        finishes(|| {
            let transport = TestTransport::new();
            let logger = Logger::builder().transport(transport.clone()).build();
            futures::executor::block_on(async {
                info_async!(logger, "generated").await;
            });
            logger.flush().unwrap();
            assert_eq!(transport.get_logs()[0].message, "generated");
        });
    }

    // Generate the `AsyncLoggerMethods` trait to exercise the method generator.
    #[cfg(feature = "async-log")]
    crate::create_async_log_methods!(info);

    #[cfg(feature = "async-log")]
    #[test]
    fn test_create_async_log_methods_generates_working_method() {
        finishes(|| {
            let transport = TestTransport::new();
            let logger = Logger::builder().transport(transport.clone()).build();
            futures::executor::block_on(async {
                logger.info_async("via method", None).await;
            });
            logger.flush().unwrap();
            assert_eq!(transport.get_logs()[0].message, "via method");
        });
    }

    #[test]
    fn test_drop_oldest_evicts_head_and_delivers_newest() {
        finishes(|| {
            let (permit_tx, permits) = futures::channel::mpsc::unbounded::<()>();
            let transport = PermittedTransport { permits };
            let inspect = Arc::new(Mutex::new(Vec::<String>::new()));

            // Wrap PermittedTransport so the sink writes are observable.
            struct Wrapped {
                inner: PermittedTransport,
                seen: Arc<Mutex<Vec<String>>>,
            }
            impl Transport for Wrapped {
                const MEDIUM: winston_transport::Medium = winston_transport::Medium::Local;

                async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
                    let message = entry.info.message.clone();
                    self.inner.log(entry).await?;
                    self.seen.lock().unwrap().push(message);
                    Ok(())
                }
            }

            let lt = LoggerTransport::new(Wrapped {
                inner: transport,
                seen: Arc::clone(&inspect),
            })
            .with_queue_capacity(2)
            .with_overflow_policy(OverflowPolicy::DropOldest);
            let logger = Logger::builder().transport(lt).build();
            let lt_handle = logger.core.routing().routes[0].handle;
            let _permit_guard = PermitGuard(permit_tx.clone());

            // Block the sink so the mailbox saturates and DropOldest evicts.
            for i in 0..32 {
                logger.log(LogInfo::new("info", format!("msg-{:02}", i)));
            }
            std::thread::sleep(std::time::Duration::from_millis(150));

            let stats = logger.transport_stats(lt_handle).expect("stats present");
            // DropOldest counts every eviction as a drop; with cap=2 + 32
            // entries, expect many drops as the head is repeatedly evicted.
            assert!(
                stats.dropped_total > 0,
                "expected DropOldest evictions; stats={:?}",
                stats
            );

            // Release the gate, drain, and verify the surviving entries are
            // the *newest* ones (DropOldest semantics, not DropNewest).
            for _ in 0..512 {
                let _ = permit_tx.unbounded_send(());
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
            logger.flush().unwrap();

            let seen = inspect.lock().unwrap().clone();
            assert!(!seen.is_empty(), "sink saw nothing");
            // The last entry the sink saw must be the latest one logged —
            // DropOldest would never evict the newest.
            assert_eq!(seen.last().unwrap(), "msg-31");
        });
    }
}
