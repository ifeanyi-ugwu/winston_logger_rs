use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

use arc_swap::ArcSwap;
use futures::channel::mpsc as fmpsc;
use futures::future::join_all;
use logform::{json, IntoFormatPipeline, LogInfo};
use winston_transport::{DynQueryHandle, LogQuery, TransportError};

use super::{AddTransportError, FlushError, TransportHandle, TransportQueryResult};
use crate::{
    delivery::{in_close, is_delivering},
    logger_options::LoggerOptions,
    logger_transport::{IntoLoggerTransport, LoggerTransport},
    pipeline::{
        self, build_route, BackpressureEvent, Closing, EventSenders, Retired, Routing,
        TransportStats, TransportStatsMap,
    },
};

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
    pub(super) routing: ArcSwap<Routing>,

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
    pub(super) fn new(options: Option<LoggerOptions>, spawn_fn: pipeline::SpawnFn) -> Self {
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

    pub(super) fn is_closed(&self) -> bool {
        self.is_closed.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn routing(&self) -> Arc<Routing> {
        self.routing.load_full()
    }

    pub(super) fn log(&self, entry: LogInfo) {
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
    pub(super) async fn log_async(&self, entry: LogInfo) {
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

    pub(super) fn log_prechecked(&self, entry: LogInfo) {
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

    pub(super) fn flush(&self) -> Result<(), FlushError> {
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

    pub(super) async fn flush_async(&self) {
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

    pub(super) fn close(&self) {
        self.close_once();
        // The check keeps an executor out of the common case: `close` after
        // `close_async` can run inside one.
        let unfinished = self.unfinished();
        if self.can_wait(&unfinished) {
            futures::executor::block_on(join_all(unfinished.iter().map(Closing::close)));
        }
    }

    pub(super) async fn close_async(&self) {
        if let Some(retired) = self.begin_close() {
            retired.close(&self.stats_map).await;
        }
        let unfinished = self.unfinished();
        if self.can_wait(&unfinished) {
            join_all(unfinished.iter().map(Closing::close)).await;
        }
    }

    pub(super) async fn query(&self, options: &LogQuery) -> Vec<TransportQueryResult> {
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

    pub(super) fn refuse_query(&self) -> Vec<TransportQueryResult> {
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

    pub(super) fn add_transport(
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

    pub(super) fn transport_stats(&self, handle: TransportHandle) -> Option<TransportStats> {
        self.stats_map
            .read()
            .unwrap()
            .get(&handle)
            .map(|s| s.snapshot())
    }

    pub(super) fn subscribe_backpressure(&self) -> fmpsc::UnboundedReceiver<BackpressureEvent> {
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

    pub(super) fn remove_transport(&self, handle: TransportHandle) -> bool {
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

    pub(super) fn configure(&self, options: LoggerOptions) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{test_support::finishes, Logger};
    use logform::FormattedEntry;
    use winston_transport::{Transport, TransportResult};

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
}
