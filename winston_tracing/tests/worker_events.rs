//! Transports that emit tracing events of their own while writing.

mod common;

use std::{
    sync::{mpsc, Arc, Mutex, OnceLock},
    thread,
};

use common::{finishes, Capture, Recorder};
use logform::FormattedEntry;
use tracing::{dispatcher, Dispatch};
use tracing_subscriber::prelude::*;
use winston::{default_spawner, Logger, LoggerTransport, Medium, Transport, TransportResult};
use winston_tracing::{prelude::*, DirectLayer, SpanEvents};

/// Emits one event, in a span, into `dispatch` for each entry it writes. Workers run on
/// their own threads, which do not inherit a test's scoped subscriber.
struct Chatty {
    inner: Capture,
    dispatch: Arc<OnceLock<Dispatch>>,
    before_write: Box<dyn FnMut() + Send + Sync>,
}

impl Transport for Chatty {
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        (self.before_write)();
        dispatcher::with_default(self.dispatch.get().unwrap(), || {
            tracing::info_span!("write").in_scope(|| tracing::info!("from the transport"));
        });
        self.inner.log(entry).await
    }
}

#[test]
fn a_direct_transport_does_not_log_its_own_events() {
    let (capture, neighbour) = (Capture::default(), Recorder::default());
    let dispatch = Arc::new(OnceLock::new());
    let layer = DirectLayer::builder(default_spawner())
        .transport(Chatty {
            inner: capture.clone(),
            dispatch: Arc::clone(&dispatch),
            before_write: Box::new(|| {}),
        })
        .build();
    let subscriber = tracing_subscriber::registry()
        .with(layer.clone())
        .with(neighbour.clone());
    dispatch.set(Dispatch::new(subscriber)).unwrap();

    dispatcher::with_default(dispatch.get().unwrap(), || tracing::info!("request"));
    // An event the transport fed back is queued by the end of the first flush
    // and written by the end of the second.
    layer.flush();
    layer.flush();

    assert_eq!(capture.messages(), ["request"]);
    // The transport runs on a worker thread, so its events and "request" reach
    // the neighbour in either order.
    let mut seen = neighbour.seen();
    seen.sort();
    assert_eq!(seen, ["from the transport", "request", "span write"]);
}

#[test]
fn a_logger_transport_does_not_log_its_own_events_or_spans() {
    let (capture, neighbour) = (Capture::default(), Recorder::default());
    let dispatch = Arc::new(OnceLock::new());
    let logger = Arc::new(
        Logger::builder()
            .transport(Chatty {
                inner: capture.clone(),
                dispatch: Arc::clone(&dispatch),
                before_write: Box::new(|| {}),
            })
            .build(),
    );
    let layer = Arc::clone(&logger)
        .layer()
        .with_span_events(SpanEvents::default().on_new().on_close());
    let subscriber = tracing_subscriber::registry()
        .with(layer)
        .with(neighbour.clone());
    dispatch.set(Dispatch::new(subscriber)).unwrap();

    dispatcher::with_default(dispatch.get().unwrap(), || tracing::info!("request"));
    // As above: two flushes see anything the transport fed back.
    logger.flush().unwrap();
    logger.flush().unwrap();

    assert_eq!(capture.messages(), ["request"]);
    // The transport runs on a worker thread, so its events and "request" reach
    // the neighbour in either order.
    let mut seen = neighbour.seen();
    seen.sort();
    assert_eq!(seen, ["from the transport", "request", "span write"]);
}

#[test]
fn a_logger_transport_that_emits_on_a_full_queue_does_not_wait_for_itself() {
    let capture = Capture::default();
    let dispatch = Arc::new(OnceLock::new());
    let (started, on_start) = mpsc::sync_channel(8);
    let (go, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let transport = Chatty {
        inner: capture.clone(),
        dispatch: Arc::clone(&dispatch),
        before_write: Box::new(move || {
            started.send(()).unwrap();
            // Returns at once when the test has dropped `go`.
            let _ = wait.lock().unwrap().recv();
        }),
    };
    let logger = Arc::new(Logger::builder().build());
    let handle = logger
        .add_transport(LoggerTransport::new(transport).with_queue_capacity(1))
        .unwrap();
    let subscriber = tracing_subscriber::registry().with(Arc::clone(&logger).layer());
    dispatch.set(Dispatch::new(subscriber)).unwrap();

    dispatcher::with_default(dispatch.get().unwrap(), || {
        tracing::info!("being written");
        on_start.recv().unwrap();
        tracing::info!("fills the queue");
    });
    drop(go);

    let flushed = Arc::clone(&logger);
    finishes("flush", move || flushed.flush().unwrap());
    assert_eq!(capture.messages(), ["being written", "fills the queue"]);
    // The transport's event was left out, not dropped by the full queue.
    assert_eq!(logger.transport_stats(handle).unwrap().dropped_total, 0);
}

/// Opens a span for each write and has another thread drop it.
struct HandsOffSpan {
    inner: Capture,
    dispatch: Arc<OnceLock<Dispatch>>,
    started: mpsc::Sender<()>,
    go: Mutex<mpsc::Receiver<()>>,
}

impl Transport for HandsOffSpan {
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        let _ = self.started.send(());
        // Returns at once when the test has dropped its end.
        let _ = self.go.lock().unwrap().recv();
        let dispatch = self.dispatch.get().unwrap();
        let span = dispatcher::with_default(dispatch, || tracing::info_span!("write"));
        thread::spawn(move || drop(span)).join().unwrap();
        self.inner.log(entry).await
    }
}

/// Logs one event that starts being written and one that waits behind it.
fn log_two_through_hands_off_span(capacity: usize) -> Vec<String> {
    let capture = Capture::default();
    let dispatch = Arc::new(OnceLock::new());
    let (started, on_start) = mpsc::channel();
    let (go, wait) = mpsc::channel();
    let transport = HandsOffSpan {
        inner: capture.clone(),
        dispatch: Arc::clone(&dispatch),
        started,
        go: Mutex::new(wait),
    };
    let logger = Arc::new(
        Logger::builder()
            .transport(LoggerTransport::new(transport).with_queue_capacity(capacity))
            .build(),
    );
    let layer = Arc::clone(&logger)
        .layer()
        .with_span_events(SpanEvents::default().on_new().on_close());
    let subscriber = tracing_subscriber::registry().with(layer);
    dispatch.set(Dispatch::new(subscriber)).unwrap();

    dispatcher::with_default(dispatch.get().unwrap(), || {
        tracing::info!("first");
        on_start.recv().unwrap();
        tracing::info!("second");
    });
    drop(go);
    finishes("flush", move || {
        logger.flush().unwrap();
        logger.flush().unwrap();
    });
    capture.messages()
}

#[test]
fn a_transports_span_closed_on_another_thread_is_not_logged() {
    assert_eq!(log_two_through_hands_off_span(1024), ["first", "second"]);
}

#[test]
fn a_transports_span_closed_on_another_thread_does_not_wait_on_a_full_queue() {
    assert_eq!(log_two_through_hands_off_span(1), ["first", "second"]);
}
