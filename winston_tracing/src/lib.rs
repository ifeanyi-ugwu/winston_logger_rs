#![doc = include_str!("../README.md")]

mod fields;
mod reentry;

use fields::{event_entry, level_name, record_span, span_entry, store_span};
use logform::{FormatPipeline, FormattedEntry};
use reentry::MutedTask;
use std::sync::Arc;
use tracing::{span, Event, Subscriber};
use tracing_subscriber::{filter::LevelFilter, layer::Context, registry::LookupSpan, Layer};
use winston::{
    is_delivering, Fanout, Formatted, Logger, OverflowPolicy, Queued, Sink, SpawnFn, TransportStats,
};
use winston_transport::Transport;

/// A lightweight [`tracing_subscriber::Layer`] that routes tracing events
/// directly into one or more sinks — no [`Logger`] required.
///
/// The layer is a [`Formatted`] stage over a [`Fanout`] of [`Sink`]s. Each
/// transport added with [`transport`](DirectLayerBuilder::transport) gets its
/// own bounded queue and worker task, spawned via the `SpawnFn` passed to the
/// builder. The queue drops the newest entry when full, so the tracing callback
/// never blocks on a slow transport. Drops are counted in
/// [`transport_stats`](DirectLayer::transport_stats). A transport that blocks
/// its thread holds up every worker on that thread, as with
/// [`single_threaded_spawner`](winston::single_threaded_spawner).
///
/// A sink added with [`sink`](DirectLayerBuilder::sink) is offered every entry
/// as is; a sink that answers [`Offer::Pending`](winston::Offer::Pending) makes
/// the callback block until it takes the entry or closes.
///
/// Events emitted by a format, a sink or a transport while it delivers an entry
/// are not logged; see the crate documentation for what that does not cover.
///
/// [`level`](DirectLayerBuilder::level) limits this layer without affecting
/// the rest of the subscriber. The cost is that `tracing` cannot skip verbose
/// callsites on its behalf. To skip them for the whole subscriber, add a
/// [`LevelFilter`] as a layer of its own.
///
/// # Example
///
/// ```rust,no_run
/// use tracing_subscriber::prelude::*;
/// use winston_tracing::DirectLayer;
/// use winston::{default_spawner, WriteSink};
///
/// tracing_subscriber::registry()
///     .with(
///         DirectLayer::builder(default_spawner())
///             .format(winston::format::json())
///             .sink(WriteSink::new(std::io::stdout()))
///             .build(),
///     )
///     .init();
///
/// tracing::info!(user_id = 42, "user logged in");
/// ```
#[derive(Clone)]
pub struct DirectLayer {
    sink: Arc<Formatted<Fanout<FormattedEntry>>>,
    has_sinks: bool,
    queues: Vec<Queued>,
    max_level: LevelFilter,
}

impl DirectLayer {
    /// Queue depth of each transport added with
    /// [`transport`](DirectLayerBuilder::transport).
    pub const QUEUE_CAPACITY: usize = 1024;

    /// Starts a layer with no sinks and no format, at [`LevelFilter::TRACE`]. Without a
    /// format, sinks and transports get each entry unrendered.
    ///
    /// `spawn_fn` runs the worker of each [`transport`](DirectLayerBuilder::transport),
    /// and is called as the transport is added.
    /// [`default_spawner`](winston::default_spawner) gives each one an OS thread.
    pub fn builder(spawn_fn: SpawnFn) -> DirectLayerBuilder {
        DirectLayerBuilder {
            spawn_fn,
            format: None,
            sinks: Vec::new(),
            queues: Vec::new(),
            max_level: LevelFilter::TRACE,
        }
    }

    /// Block until every event emitted so far has been written by every
    /// transport and flushed. Clones share the sinks, so keep a clone before
    /// handing the layer to the subscriber.
    ///
    /// Called from a transport or a [`WriteSink`](winston::WriteSink)'s writer
    /// ([`is_delivering`] is `true`), this returns at once without flushing. A
    /// worker cannot wait for itself.
    ///
    /// This blocks the calling thread, so it never returns where the
    /// transports' workers need that thread to run, as on a current-thread
    /// async runtime. Use [`flush_async`](Self::flush_async) there.
    ///
    /// # Panics
    ///
    /// Panics inside a `futures` executor, such as
    /// `futures::executor::block_on`, which cannot be nested.
    pub fn flush(&self) {
        if is_delivering() {
            return;
        }
        futures::executor::block_on(self.flush_async());
    }

    /// Async twin of [`flush`](Self::flush). It yields while the transports
    /// drain, so their workers can share the caller's thread. A transport of
    /// this layer must not await it: its worker would wait for itself forever.
    pub async fn flush_async(&self) {
        MutedTask(self.sink.flush()).await;
    }

    /// [`flush`](Self::flush), then close every transport and end its worker.
    /// Events emitted afterwards are discarded.
    ///
    /// Call this before the process exits. A subscriber installed with `init`
    /// is never dropped, so nothing else closes the transports, and entries
    /// still queued are lost.
    ///
    /// ```rust
    /// use tracing_subscriber::prelude::*;
    /// use winston::default_spawner;
    /// use winston_tracing::DirectLayer;
    ///
    /// let layer = DirectLayer::builder(default_spawner())
    ///     .transport(winston::transports::File::builder()
    ///         .filename(std::env::temp_dir().join("winston-tracing-close.log"))
    ///         .build())
    ///     .build();
    /// tracing_subscriber::registry().with(layer.clone()).init();
    ///
    /// tracing::info!("last words");
    /// layer.close();
    /// ```
    ///
    /// This blocks the calling thread, so it never returns where the
    /// transports' workers need that thread to run, as on a current-thread
    /// async runtime. Use [`close_async`](Self::close_async) there.
    ///
    /// Called from a transport or a [`WriteSink`](winston::WriteSink)'s writer
    /// ([`is_delivering`] is `true`), this returns at once and closes nothing.
    ///
    /// # Panics
    ///
    /// Panics inside a `futures` executor, such as
    /// `futures::executor::block_on`, which cannot be nested.
    pub fn close(&self) {
        if is_delivering() {
            return;
        }
        futures::executor::block_on(self.close_async());
    }

    /// Async twin of [`close`](Self::close). It yields while the transports
    /// drain, so their workers can share the caller's thread. A transport of
    /// this layer must not await it: its worker would wait for itself forever.
    pub async fn close_async(&self) {
        MutedTask(self.sink.close()).await;
    }

    /// Counters of each transport added with
    /// [`transport`](DirectLayerBuilder::transport), in the order they were
    /// added. `dropped_total` counts entries lost to a full queue.
    pub fn transport_stats(&self) -> Vec<TransportStats> {
        self.queues.iter().map(Queued::stats).collect()
    }
}

/// Builder for [`DirectLayer`], from [`DirectLayer::builder`]. One format serves
/// every sink.
pub struct DirectLayerBuilder {
    spawn_fn: SpawnFn,
    format: Option<Arc<FormatPipeline>>,
    sinks: Vec<Arc<dyn Sink<FormattedEntry>>>,
    queues: Vec<Queued>,
    max_level: LevelFilter,
}

impl DirectLayerBuilder {
    /// Set the logform format pipeline. All events pass through this before
    /// reaching sinks. A format that returns `None` drops the entry.
    pub fn format<F>(mut self, format: F) -> Self
    where
        F: logform::IntoFormatPipeline,
    {
        self.format = Some(Arc::new(format.into_format_pipeline()));
        self
    }

    /// Add a transport behind its own bounded queue and worker task. Multiple
    /// transports each receive every (post-format) entry.
    pub fn transport<T>(mut self, transport: T) -> Self
    where
        T: Transport,
    {
        let queued = Queued::new(
            transport,
            &self.spawn_fn,
            DirectLayer::QUEUE_CAPACITY,
            OverflowPolicy::DropNewest,
        );
        self.queues.push(queued.clone());
        self.sink(queued)
    }

    /// Add any sink, such as a [`Queued`] with a different overflow policy or a
    /// [`WriteSink`](winston::WriteSink). Keep a clone of a `Queued`, or an
    /// `Arc` of any other sink, to read its counters.
    pub fn sink<S>(mut self, sink: S) -> Self
    where
        S: Sink<FormattedEntry> + 'static,
    {
        self.sinks.push(Arc::new(sink));
        self
    }

    /// Drop events more verbose than `level`. Every event passes by default.
    ///
    /// The level applies to this layer alone: neighbouring layers still see
    /// every event, and spans of any level still contribute their fields to
    /// the events inside them.
    ///
    /// Takes a [`Level`](tracing::Level) or a [`LevelFilter`]. Parse a configured name with
    /// `"warn".parse::<LevelFilter>()`, which rejects unknown names.
    pub fn level(mut self, level: impl Into<LevelFilter>) -> Self {
        self.max_level = level.into();
        self
    }

    /// Finishes the layer. Without a sink or a transport it logs nothing.
    pub fn build(self) -> DirectLayer {
        DirectLayer {
            has_sinks: !self.sinks.is_empty(),
            sink: Arc::new(Formatted::new(self.format, Fanout::new(self.sinks))),
            queues: self.queues,
            max_level: self.max_level,
        }
    }
}

impl<S> Layer<S> for DirectLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        store_span(attrs, id, &ctx);
    }

    fn on_record(&self, id: &span::Id, values: &span::Record<'_>, ctx: Context<'_, S>) {
        record_span(id, values, &ctx);
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let Some(_muted) = reentry::enter() else {
            return;
        };
        if self.has_sinks && *event.metadata().level() <= self.max_level {
            self.sink.offer(event_entry(event, &ctx)).block();
        }
    }
}

/// Controls which span lifecycle transitions emit an entry.
///
/// By default nothing is emitted — only tracing events pass through.
/// Chain [`on_new`](SpanEvents::on_new) and [`on_close`](SpanEvents::on_close)
/// to opt into the phases you care about.
///
/// An entry has the span's name as its message and carries the fields of the
/// span and of the spans around it. `span` names the enclosing span.
///
/// `on_close` entries include `duration_ms`, the time from the span's creation
/// to its close as a fractional number of milliseconds. It counts time the span
/// spent idle, so for an async task it is the elapsed time, not the busy time.
/// A `duration_ms` field recorded on the span itself is kept instead.
///
/// # Example
///
/// ```rust,no_run
/// use winston_tracing::{SpanEvents, WinstonLayer};
/// use winston::Logger;
/// use winston_tracing::prelude::*;
/// use tracing_subscriber::prelude::*;
///
/// tracing_subscriber::registry()
///     .with(
///         Logger::builder()
///             .transport(winston::transports::stdout())
///             .build()
///             .layer()
///             .with_span_events(SpanEvents::default().on_close()),
///     )
///     .init();
/// ```
#[derive(Default, Clone)]
pub struct SpanEvents {
    new: bool,
    close: bool,
}

impl SpanEvents {
    /// Emits an entry when a span is created, not each time it is entered. Of the
    /// span's own fields it has those set at creation, not those recorded later. It
    /// has the span's level and is left out if the logger does not log that level. Off
    /// by default.
    pub fn on_new(mut self) -> Self {
        self.new = true;
        self
    }

    /// Emits an entry when a span closes, not each time it is exited: its last handle
    /// is dropped and its child spans have closed. It has the fields recorded during
    /// the span's life and the [`duration_ms`](SpanEvents). It has the span's level and
    /// is left out if the logger does not log that level. Off by default.
    pub fn on_close(mut self) -> Self {
        self.close = true;
        self
    }
}

/// A [`tracing_subscriber::Layer`] that routes tracing events into a Winston [`Logger`].
///
/// Span fields are collected and merged into every event that fires within the span,
/// with child span fields overriding parent fields, and event fields overriding both.
/// Span fields named `target`, `module_path`, `file` or `line` are left out, because
/// those keys give the event's own source location.
///
/// The logger's level is read for each entry, so a change made with
/// [`Logger::configure`] applies from the next event. It limits this layer
/// alone: neighbouring layers still see every event, and spans of any level
/// still contribute their fields. To skip verbose callsites for the whole
/// subscriber, add a [`LevelFilter`] as a layer of its own. The filter then
/// caps what a raised logger level can let through.
///
/// Events emitted by a transport while it delivers an entry, or by a format this
/// layer is running, are not logged; see the crate documentation for what that
/// does not cover.
///
/// Use this when the application also logs through the same [`Logger`], or needs
/// levels and formats per transport, reconfiguration at runtime, or entries for
/// spans opening and closing. [`DirectLayer`] has none of those and needs no
/// logger. Both run one worker per queued transport.
///
/// Span entries are opt-in via [`with_span_events`](WinstonLayer::with_span_events).
pub struct WinstonLayer {
    logger: Arc<Logger>,
    span_events: SpanEvents,
}

impl WinstonLayer {
    /// Wraps `logger`, with span entries off. The layer gives no access to the logger
    /// afterwards, so pass an `Arc` and keep a clone to flush or close it.
    ///
    /// The five `tracing` levels log as `error`, `warn`, `info`, `debug` and `trace`.
    /// A custom level table that lacks one of these names never logs that level.
    pub fn new(logger: impl Into<Arc<Logger>>) -> Self {
        Self {
            logger: logger.into(),
            span_events: SpanEvents::default(),
        }
    }

    /// Emit log entries for span lifecycle events.
    pub fn with_span_events(mut self, config: SpanEvents) -> Self {
        self.span_events = config;
        self
    }

    fn log_span<S>(&self, id: &span::Id, ctx: &Context<'_, S>, closing: bool)
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        let Some(_muted) = reentry::enter() else {
            return;
        };
        let span = ctx.span(id).expect("span not found, this is a bug");
        if !self
            .logger
            .is_level_enabled(level_name(span.metadata().level()))
        {
            return;
        }
        if let Some(entry) = span_entry(&span, closing) {
            self.logger.log(entry);
        }
    }
}

/// Extension trait that lets a [`Logger`] (or `Arc<Logger>`) produce a
/// [`tracing_subscriber`] layer directly.
///
/// # Example
///
/// ```rust,no_run
/// use tracing_subscriber::prelude::*;
/// use winston::Logger;
/// use winston_tracing::prelude::*;
///
/// tracing_subscriber::registry()
///     .with(
///         Logger::builder()
///             .transport(winston::transports::stdout())
///             .build()
///             .layer(),
///     )
///     .init();
///
/// tracing::info!(user_id = 42, "user logged in");
/// ```
///
/// When you need a handle to the logger after handing it to the subscriber
/// (e.g. to flush on shutdown), wrap in `Arc` first. An installed subscriber is
/// never dropped, so nothing else writes out the queued entries before the
/// process exits:
///
/// ```rust,no_run
/// use std::sync::Arc;
/// use tracing_subscriber::prelude::*;
/// use winston::Logger;
/// use winston_tracing::prelude::*;
///
/// let logger = Arc::new(
///     Logger::builder()
///         .transport(winston::transports::stdout())
///         .build(),
/// );
///
/// tracing_subscriber::registry()
///     .with(Arc::clone(&logger).layer())
///     .init();
///
/// tracing::info!("hello");
/// logger.flush().unwrap();
/// ```
pub trait LoggerTracingExt {
    /// The same as [`WinstonLayer::new`]. It consumes `self`, so clone an `Arc` first
    /// to keep the logger.
    fn layer(self) -> WinstonLayer;
}

impl LoggerTracingExt for Logger {
    fn layer(self) -> WinstonLayer {
        WinstonLayer::new(self)
    }
}

impl LoggerTracingExt for Arc<Logger> {
    fn layer(self) -> WinstonLayer {
        WinstonLayer::new(self)
    }
}

impl<S> Layer<S> for WinstonLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        store_span(attrs, id, &ctx);

        if self.span_events.new {
            self.log_span(id, &ctx, false);
        }
    }

    fn on_record(&self, id: &span::Id, values: &span::Record<'_>, ctx: Context<'_, S>) {
        record_span(id, values, &ctx);
    }

    fn on_close(&self, id: span::Id, ctx: Context<'_, S>) {
        if self.span_events.close {
            self.log_span(&id, &ctx, true);
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let Some(_muted) = reentry::enter() else {
            return;
        };
        // Building the entry copies every field in scope, so check first.
        if self
            .logger
            .is_level_enabled(level_name(event.metadata().level()))
        {
            self.logger.log(event_entry(event, &ctx));
        }
    }
}

/// Brings [`LoggerTracingExt`] into scope. `with` and `init` on a subscriber also
/// need `tracing_subscriber::prelude`.
pub mod prelude {
    pub use super::LoggerTracingExt;
}

#[cfg(test)]
mod tests {
    use super::*;
    use logform::{FinalizeExt, Format, LogInfo};
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::prelude::*;
    use winston::default_spawner;
    use winston_transport::TransportResult;

    /// Test transport: pushes each entry into a shared `Vec`. Cloning shares
    /// the underlying `Arc<Mutex<Vec<LogInfo>>>` so the test thread retains a
    /// handle to inspect what was written even after the consumer takes the
    /// transport.
    #[derive(Clone)]
    struct CaptureTransport(Arc<Mutex<Vec<LogInfo>>>);

    impl Transport for CaptureTransport {
        const MEDIUM: winston_transport::Medium = winston_transport::Medium::Local;

        async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
            self.0.lock().unwrap().push(entry.info);
            Ok(())
        }
    }

    fn capture() -> (CaptureTransport, Arc<Mutex<Vec<LogInfo>>>) {
        let store = Arc::new(Mutex::new(Vec::new()));
        (CaptureTransport(store.clone()), store)
    }

    /// Per-test-event grace period: enqueue is fire-and-forget into the
    /// per-transport WritableStream task, so test assertions need a moment
    /// for the task to drain. 100ms is generous for the in-memory writes
    /// these tests do; the alternative would be to also flush, which means
    /// taking a `Logger` route — that defeats the point of `DirectLayer`'s
    /// no-Logger story.
    fn drain() {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    #[test]
    fn direct_event_fields_become_meta() {
        let (transport, captured) = capture();
        let _guard = tracing_subscriber::registry()
            .with(
                DirectLayer::builder(default_spawner())
                    .transport(transport)
                    .build(),
            )
            .set_default();

        tracing::info!(user_id = 42u64, "login");
        drain();

        let logs = captured.lock().unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].level, "info");
        assert_eq!(logs[0].message, "login");
        assert_eq!(logs[0].meta["user_id"], serde_json::json!(42u64));
    }

    #[test]
    fn direct_span_fields_propagate() {
        let (transport, captured) = capture();
        let _guard = tracing_subscriber::registry()
            .with(
                DirectLayer::builder(default_spawner())
                    .transport(transport)
                    .build(),
            )
            .set_default();

        let span = tracing::info_span!("request", request_id = "abc");
        let _enter = span.enter();
        tracing::warn!("slow");
        drain();

        let logs = captured.lock().unwrap();
        assert_eq!(logs[0].meta["request_id"], serde_json::json!("abc"));
        assert_eq!(logs[0].meta["span"], serde_json::json!("request"));
    }

    #[test]
    fn direct_format_can_drop_entry() {
        struct DropAll;
        impl Format<LogInfo> for DropAll {
            type Out = LogInfo;
            fn transform(&self, _: LogInfo) -> Option<LogInfo> {
                None
            }
        }

        let (transport, captured) = capture();
        let _guard = tracing_subscriber::registry()
            .with(
                DirectLayer::builder(default_spawner())
                    .format(DropAll.into_pipeline())
                    .transport(transport)
                    .build(),
            )
            .set_default();

        tracing::info!("should be dropped");
        drain();

        assert!(captured.lock().unwrap().is_empty());
    }

    #[test]
    fn direct_format_can_mutate_entry() {
        struct AddField;
        impl Format<LogInfo> for AddField {
            type Out = LogInfo;
            fn transform(&self, mut info: LogInfo) -> Option<LogInfo> {
                info.meta
                    .insert("injected".to_string(), serde_json::json!(true));
                Some(info)
            }
        }

        let (transport, captured) = capture();
        let _guard = tracing_subscriber::registry()
            .with(
                DirectLayer::builder(default_spawner())
                    .format(AddField.into_pipeline())
                    .transport(transport)
                    .build(),
            )
            .set_default();

        tracing::info!("hello");
        drain();

        let logs = captured.lock().unwrap();
        assert_eq!(logs[0].meta["injected"], serde_json::json!(true));
    }

    #[test]
    fn direct_multiple_transports_each_receive_entry() {
        let (t1, c1) = capture();
        let (t2, c2) = capture();
        let _guard = tracing_subscriber::registry()
            .with(
                DirectLayer::builder(default_spawner())
                    .transport(t1)
                    .transport(t2)
                    .build(),
            )
            .set_default();

        tracing::info!("broadcast");
        drain();

        assert_eq!(c1.lock().unwrap().len(), 1);
        assert_eq!(c2.lock().unwrap().len(), 1);
    }

    #[test]
    fn direct_level_filter_drops_below_min() {
        let (transport, captured) = capture();
        let _guard = tracing_subscriber::registry()
            .with(
                DirectLayer::builder(default_spawner())
                    .level(LevelFilter::WARN)
                    .transport(transport)
                    .build(),
            )
            .set_default();

        tracing::info!("filtered out");
        tracing::debug!("also filtered");
        tracing::warn!("passes");
        tracing::error!("also passes");
        drain();

        let logs = captured.lock().unwrap();
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0].level, "warn");
        assert_eq!(logs[1].level, "error");
    }

    #[test]
    fn direct_flush_waits_for_delivery() {
        let (transport, captured) = capture();
        let layer = DirectLayer::builder(default_spawner())
            .transport(transport)
            .build();
        let _guard = tracing_subscriber::registry()
            .with(layer.clone())
            .set_default();

        for i in 0..50 {
            tracing::info!(i, "event");
        }
        layer.flush();

        assert_eq!(captured.lock().unwrap().len(), 50);
    }

    #[test]
    fn direct_accepts_any_sink() {
        let out = Arc::new(Mutex::new(Vec::<u8>::new()));

        struct Shared(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Shared {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let _guard = tracing_subscriber::registry()
            .with(
                DirectLayer::builder(default_spawner())
                    .sink(winston::WriteSink::new(Shared(Arc::clone(&out))))
                    .build(),
            )
            .set_default();

        tracing::info!("synchronous line");

        // No drain: a WriteSink has no queue, so the line is there on return.
        let written = String::from_utf8(out.lock().unwrap().clone()).unwrap();
        assert!(written.contains("synchronous line"), "got {written:?}");
    }

    #[test]
    fn direct_dropping_the_layer_still_delivers_queued_entries() {
        let (transport, captured) = capture();
        {
            let _guard = tracing_subscriber::registry()
                .with(
                    DirectLayer::builder(default_spawner())
                        .transport(transport)
                        .build(),
                )
                .set_default();
            for _ in 0..50 {
                tracing::info!("queued");
            }
        }
        drain();

        assert_eq!(captured.lock().unwrap().len(), 50);
    }

    #[test]
    fn direct_no_transports_does_not_panic() {
        let _guard = tracing_subscriber::registry()
            .with(DirectLayer::builder(default_spawner()).build())
            .set_default();

        tracing::info!("no transports configured");
    }

    fn make_logger_and_capture() -> (Arc<Logger>, Arc<Mutex<Vec<LogInfo>>>) {
        let (transport, captured) = capture();
        let logger = Arc::new(
            Logger::builder()
                .level("trace")
                .format(logform::passthrough().into_pipeline())
                .transport(transport)
                .build(),
        );
        (logger, captured)
    }

    #[test]
    fn winston_event_fields_become_meta() {
        let (logger, captured) = make_logger_and_capture();
        let _guard = tracing_subscriber::registry()
            .with(Arc::clone(&logger).layer())
            .set_default();

        tracing::info!(user_id = 42u64, "login");
        logger.flush().unwrap();

        let logs = captured.lock().unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].level, "info");
        assert_eq!(logs[0].message, "login");
        assert_eq!(logs[0].meta["user_id"], serde_json::json!(42u64));
    }

    #[test]
    fn winston_span_fields_propagate_into_events() {
        let (logger, captured) = make_logger_and_capture();
        let _guard = tracing_subscriber::registry()
            .with(Arc::clone(&logger).layer())
            .set_default();

        let span = tracing::info_span!("request", request_id = "abc-123");
        let _enter = span.enter();
        tracing::warn!("something went wrong");
        logger.flush().unwrap();

        let logs = captured.lock().unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].meta["request_id"], serde_json::json!("abc-123"));
        assert_eq!(logs[0].meta["span"], serde_json::json!("request"));
    }

    #[test]
    fn winston_event_fields_override_span_fields() {
        let (logger, captured) = make_logger_and_capture();
        let _guard = tracing_subscriber::registry()
            .with(Arc::clone(&logger).layer())
            .set_default();

        let span = tracing::info_span!("work", key = "from-span");
        let _enter = span.enter();
        tracing::info!(key = "from-event", "override");
        logger.flush().unwrap();

        let logs = captured.lock().unwrap();
        assert_eq!(logs[0].meta["key"], serde_json::json!("from-event"));
    }

    #[test]
    fn winston_level_mapping() {
        let (logger, captured) = make_logger_and_capture();
        let _guard = tracing_subscriber::registry()
            .with(Arc::clone(&logger).layer())
            .set_default();

        tracing::error!("e");
        tracing::warn!("w");
        tracing::info!("i");
        tracing::debug!("d");
        tracing::trace!("t");
        logger.flush().unwrap();

        let logs = captured.lock().unwrap();
        let levels: Vec<&str> = logs.iter().map(|l| l.level.as_str()).collect();
        assert_eq!(levels, ["error", "warn", "info", "debug", "trace"]);
    }

    #[test]
    fn on_close_emits_entry_with_duration() {
        let (logger, captured) = make_logger_and_capture();
        let _guard = tracing_subscriber::registry()
            .with(
                Arc::clone(&logger)
                    .layer()
                    .with_span_events(SpanEvents::default().on_close()),
            )
            .set_default();

        {
            let span = tracing::info_span!("db_query", table = "users");
            let _enter = span.enter();
            // span drops here, triggering on_close
        }
        logger.flush().unwrap();

        let logs = captured.lock().unwrap();
        assert_eq!(logs.len(), 1);
        let entry = &logs[0];
        assert_eq!(entry.level, "info");
        assert_eq!(entry.message, "db_query");
        assert_eq!(entry.meta["table"], serde_json::json!("users"));
        assert!(
            entry.meta.contains_key("duration_ms"),
            "on_close entry must include duration_ms"
        );
    }

    #[test]
    fn on_new_emits_entry() {
        let (logger, captured) = make_logger_and_capture();
        let _guard = tracing_subscriber::registry()
            .with(
                Arc::clone(&logger)
                    .layer()
                    .with_span_events(SpanEvents::default().on_new()),
            )
            .set_default();

        let span = tracing::info_span!("handler", route = "/api/v1");
        let _enter = span.enter();
        logger.flush().unwrap();

        let logs = captured.lock().unwrap();
        assert_eq!(logs.len(), 1);
        let entry = &logs[0];
        assert_eq!(entry.level, "info");
        assert_eq!(entry.message, "handler");
        assert_eq!(entry.meta["route"], serde_json::json!("/api/v1"));
        assert!(!entry.meta.contains_key("duration_ms"));
    }

    #[test]
    fn on_new_and_close_both_emit() {
        let (logger, captured) = make_logger_and_capture();
        let _guard = tracing_subscriber::registry()
            .with(
                Arc::clone(&logger)
                    .layer()
                    .with_span_events(SpanEvents::default().on_new().on_close()),
            )
            .set_default();

        {
            let span = tracing::info_span!("tx");
            let _enter = span.enter();
        }
        logger.flush().unwrap();

        let logs = captured.lock().unwrap();
        assert_eq!(logs.len(), 2);
        // open entry has no duration, close entry does
        assert!(!logs[0].meta.contains_key("duration_ms"));
        assert!(logs[1].meta.contains_key("duration_ms"));
    }

    #[test]
    fn no_span_events_by_default() {
        let (logger, captured) = make_logger_and_capture();
        let _guard = tracing_subscriber::registry()
            .with(Arc::clone(&logger).layer())
            .set_default();

        {
            let span = tracing::info_span!("silent");
            let _enter = span.enter();
        }
        logger.flush().unwrap();

        assert!(
            captured.lock().unwrap().is_empty(),
            "span lifecycle must not emit by default"
        );
    }
}
