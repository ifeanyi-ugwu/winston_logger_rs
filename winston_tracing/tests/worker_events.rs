//! Transports that emit tracing events of their own while writing.

mod common;

use std::{
    sync::{mpsc, Arc, OnceLock},
    thread,
    time::Duration,
};

use common::{Capture, Recorder};
use logform::FormattedEntry;
use tracing::{dispatcher, Dispatch};
use tracing_subscriber::prelude::*;
use winston::{default_spawner, Logger, LoggerTransport, Medium, Transport, TransportResult};
use winston_tracing::{muted_spawner, prelude::*, DirectLayer};

/// Emits one event into `dispatch` for each entry it writes. Workers run on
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
            tracing::info!("from the transport");
        });
        self.inner.log(entry).await
    }
}

/// Runs `f` on its own thread and fails if it does not finish.
fn finishes(what: &str, f: impl FnOnce() + Send + 'static) {
    let (done, finished) = mpsc::channel();
    thread::spawn(move || {
        f();
        let _ = done.send(());
    });
    assert!(
        finished.recv_timeout(Duration::from_secs(5)).is_ok(),
        "{what} did not finish"
    );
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
    assert_eq!(neighbour.seen(), ["request", "from the transport"]);
}

#[test]
fn a_logger_transport_that_emits_on_a_full_queue_does_not_wait_for_itself() {
    let capture = Capture::default();
    let dispatch = Arc::new(OnceLock::new());
    let (started, on_start) = mpsc::sync_channel(8);
    let (go, wait) = mpsc::channel::<()>();
    let wait = std::sync::Mutex::new(wait);
    let transport = Chatty {
        inner: capture.clone(),
        dispatch: Arc::clone(&dispatch),
        before_write: Box::new(move || {
            started.send(()).unwrap();
            // Returns at once when the test has dropped `go`.
            let _ = wait.lock().unwrap().recv();
        }),
    };
    let logger = Arc::new(
        Logger::builder()
            .spawner(muted_spawner(default_spawner()))
            .transport(LoggerTransport::new(transport).with_queue_capacity(1))
            .build(),
    );
    let subscriber = tracing_subscriber::registry().with(Arc::clone(&logger).layer());
    dispatch.set(Dispatch::new(subscriber)).unwrap();

    dispatcher::with_default(dispatch.get().unwrap(), || {
        tracing::info!("being written");
        on_start.recv().unwrap();
        tracing::info!("fills the queue");
    });
    drop(go);

    finishes("flush", move || logger.flush().unwrap());
    assert_eq!(capture.messages(), ["being written", "fills the queue"]);
}
