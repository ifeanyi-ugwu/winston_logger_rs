//! Two loggers whose transports emit events into each other's layer, with both
//! workers on the caller's thread.

mod common;

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, OnceLock,
};

use common::{finishes, Capture};
use futures::{channel::mpsc, executor::LocalPool, task::LocalSpawnExt};
use logform::FormattedEntry;
use tracing::{dispatcher, Dispatch};
use tracing_subscriber::prelude::*;
use winston::{Logger, LoggerTransport, Medium, SpawnFn, Transport, TransportResult};
use winston_tracing::{prelude::*, SpanEvents};

/// Past this many writes the transport stops emitting, so that a feedback loop
/// fails the test with a count.
const RUNAWAY: usize = 1000;

struct Chatty {
    inner: Capture,
    other: Arc<OnceLock<Dispatch>>,
    writes: Arc<AtomicUsize>,
}

impl Transport for Chatty {
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        if self.writes.fetch_add(1, Ordering::SeqCst) < RUNAWAY {
            let other = self.other.get().unwrap();
            dispatcher::with_default(other, || {
                tracing::info_span!("write").in_scope(|| tracing::info!("writing"));
            });
            yield_once().await;
            dispatcher::with_default(other, || tracing::info!("after an await"));
        }
        self.inner.log(entry).await
    }
}

/// Resumes in a later poll of the worker.
async fn yield_once() {
    let mut yielded = false;
    futures::future::poll_fn(|cx| {
        if yielded {
            return std::task::Poll::Ready(());
        }
        yielded = true;
        cx.waker().wake_by_ref();
        std::task::Poll::Pending
    })
    .await;
}

struct Side {
    logger: Arc<Logger>,
    capture: Capture,
    dispatch: Arc<OnceLock<Dispatch>>,
}

/// Logs three events to one side and one to the other, then closes both.
/// Returns what each side wrote.
fn run(shared_registry: bool) -> [Vec<String>; 2] {
    let (send, mut spawned) = mpsc::unbounded();
    let spawner: SpawnFn = Arc::new(move |task| send.unbounded_send(task).unwrap());
    let dispatches: [Arc<OnceLock<Dispatch>>; 2] = Default::default();
    let writes = Arc::new(AtomicUsize::new(0));
    let side = |own: usize, other: usize| {
        let capture = Capture::default();
        let transport = Chatty {
            inner: capture.clone(),
            other: Arc::clone(&dispatches[other]),
            writes: Arc::clone(&writes),
        };
        let logger = Logger::builder()
            .spawner(Arc::clone(&spawner))
            .transport(LoggerTransport::new(transport).with_queue_capacity(4))
            .build();
        Side {
            logger: Arc::new(logger),
            capture,
            dispatch: Arc::clone(&dispatches[own]),
        }
    };
    let (a, b) = (side(0, 1), side(1, 0));
    let layer = |side: &Side| {
        Arc::clone(&side.logger)
            .layer()
            .with_span_events(SpanEvents::default().on_new().on_close())
    };
    if shared_registry {
        let both = tracing_subscriber::registry()
            .with(layer(&a))
            .with(layer(&b));
        let both = Dispatch::new(both);
        a.dispatch.set(both.clone()).unwrap();
        b.dispatch.set(both).unwrap();
    } else {
        for side in [&a, &b] {
            let own = tracing_subscriber::registry().with(layer(side));
            side.dispatch.set(Dispatch::new(own)).unwrap();
        }
    }
    let mut pool = LocalPool::new();
    while let Ok(Some(worker)) = spawned.try_next() {
        pool.spawner().spawn_local(worker).unwrap();
    }

    dispatcher::with_default(a.dispatch.get().unwrap(), || {
        for _ in 0..3 {
            tracing::info!("to a");
        }
    });
    dispatcher::with_default(b.dispatch.get().unwrap(), || tracing::info!("to b"));
    pool.run_until(async {
        // Twice, to write what the first round fed back.
        for _ in 0..2 {
            a.logger.flush_async().await;
            b.logger.flush_async().await;
        }
        a.logger.close_async().await;
        b.logger.close_async().await;
    });
    [a.capture.messages(), b.capture.messages()]
}

#[test]
fn separate_registries_do_not_feed_each_other() {
    finishes("two loggers", || {
        let [a, b] = run(false);
        assert_eq!(a, ["to a"; 3]);
        assert_eq!(b, ["to b"]);
    });
}

#[test]
fn a_shared_registry_does_not_feed_either() {
    finishes("two loggers", || {
        let [a, b] = run(true);
        assert_eq!(a, ["to a", "to a", "to a", "to b"]);
        assert_eq!(b, a);
    });
}
