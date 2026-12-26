//! A close that one of the logger's own workers started. The worker cannot wait
//! for it, so every later caller that can wait does.

mod common;

use common::finishes;
use futures::executor::block_on;
use futures::future::BoxFuture;
use futures::FutureExt;
use logform::{FormattedEntry, LogInfo};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;
use winston::{
    default_spawner, single_threaded_spawner, Logger, LoggerTransport, Offer, OverflowPolicy,
    Queued, Sink, SpawnFn, TransportHandle,
};
use winston_transport::{Medium, Transport, TransportResult};

type Action = Box<dyn FnOnce() + Send>;

/// Runs `action` while it writes its first entry, then writes slowly enough
/// that a caller that does not wait sees entries missing.
struct Slow {
    action: Option<Action>,
    written: Arc<Mutex<usize>>,
    closed: Arc<AtomicBool>,
}

impl Transport for Slow {
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
        if let Some(action) = self.action.take() {
            action();
        }
        std::thread::sleep(Duration::from_millis(5));
        *self.written.lock().unwrap() += 1;
        Ok(())
    }

    async fn close(self) -> TransportResult<()> {
        self.closed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

/// Lets a worker run `end` with ten entries queued behind the one it writes,
/// and requires that `wait`, called afterwards, returns with all of them written.
fn waits(end: fn(&Logger, TransportHandle), wait: fn(&Logger)) {
    for spawner in [default_spawner(), single_threaded_spawner()] {
        finishes(move || {
            let (hand_over, handed_over) = mpsc::channel::<(Logger, TransportHandle)>();
            let (ended_tx, ended) = mpsc::channel();
            let written = Arc::new(Mutex::new(0));
            let closed = Arc::new(AtomicBool::new(false));
            let logger = Logger::builder().spawner(spawner).build();
            let handle = logger
                .add_transport(Slow {
                    action: Some(Box::new(move || {
                        let (logger, handle) = handed_over.recv().unwrap();
                        end(&logger, handle);
                        ended_tx.send(()).unwrap();
                    })),
                    written: Arc::clone(&written),
                    closed: Arc::clone(&closed),
                })
                .unwrap();
            for i in 0..11 {
                logger.log(LogInfo::new("info", format!("{i}")));
            }
            hand_over.send((logger.clone(), handle)).unwrap();
            ended.recv().unwrap();

            wait(&logger);
            assert_eq!(*written.lock().unwrap(), 11);
            assert!(closed.load(Ordering::SeqCst), "transport not closed");
        });
    }
}

fn close(logger: &Logger, _: TransportHandle) {
    logger.close();
}

#[test]
fn close_waits_for_a_close_started_by_a_worker() {
    waits(close, |logger| logger.close());
}

#[test]
fn flush_waits_for_a_close_started_by_a_worker() {
    waits(close, |logger| logger.flush().unwrap());
}

#[test]
fn close_async_waits_for_a_close_started_by_a_worker() {
    waits(close, |logger| block_on(logger.close_async()));
}

#[test]
fn flush_async_waits_for_a_close_started_by_a_worker() {
    waits(close, |logger| block_on(logger.flush_async()));
}

#[test]
fn flush_waits_for_a_transport_a_worker_removed() {
    waits(
        |logger, handle| assert!(logger.remove_transport(handle)),
        |logger| logger.flush().unwrap(),
    );
}

#[test]
fn close_waits_for_transports_a_worker_replaced() {
    waits(
        |logger, _| logger.clear_transports(),
        |logger| logger.close(),
    );
}

/// A caller that gave up on a hung transport must still be able to drop the
/// logger, on the thread its executor runs on.
#[test]
fn dropping_a_logger_after_an_abandoned_close_does_not_wait() {
    finishes(|| {
        // The worker is never polled.
        let logger = Logger::builder()
            .spawner(Arc::new(std::mem::forget))
            .transport(common::MockTransport::new())
            .build();
        block_on(async move {
            assert!(logger.close_async().now_or_never().is_none());
            drop(logger);
        });
    });
}

#[test]
fn a_finished_logger_can_be_closed_and_flushed_inside_an_executor() {
    finishes(|| {
        let logger = Logger::builder()
            .transport(common::MockTransport::new())
            .build();
        block_on(async move {
            logger.close_async().await;
            logger.close();
            logger.flush().unwrap();
        });
    });
}

/// Returns `Pending` once from `close`.
#[derive(Default)]
struct TwoPolls {
    closed: Arc<AtomicBool>,
    /// Called from inside `close`.
    logger: Arc<OnceLock<Logger>>,
}

impl Sink<FormattedEntry> for TwoPolls {
    fn offer(&self, _: FormattedEntry) -> Offer {
        Offer::Accepted
    }
    fn flush(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            let mut polled = false;
            futures::future::poll_fn(|cx| {
                if std::mem::replace(&mut polled, true) {
                    return std::task::Poll::Ready(());
                }
                cx.waker().wake_by_ref();
                std::task::Poll::Pending
            })
            .await;
            if let Some(logger) = self.logger.get() {
                logger.close();
            }
            self.closed.store(true, Ordering::SeqCst);
        })
    }
}

/// Closes a logger from a worker that also has `direct` as a transport, then
/// closes it again from a thread that can wait.
fn close_from_a_worker_with(spawner: SpawnFn, direct: LoggerTransport) -> Logger {
    let (hand_over, handed_over) = mpsc::channel::<Logger>();
    let (ended_tx, ended) = mpsc::channel();
    let logger = Logger::builder().spawner(spawner).build();
    logger
        .add_transport(Slow {
            action: Some(Box::new(move || {
                handed_over.recv().unwrap().close();
                ended_tx.send(()).unwrap();
            })),
            written: Arc::default(),
            closed: Arc::default(),
        })
        .unwrap();
    logger.add_transport(direct).unwrap();
    logger.log(LogInfo::new("info", "x"));
    hand_over.send(logger.clone()).unwrap();
    ended.recv().unwrap();
    logger.close();
    logger
}

#[test]
fn a_direct_sink_that_needs_a_second_poll_is_closed() {
    for spawner in [default_spawner(), single_threaded_spawner()] {
        finishes(move || {
            let sink = TwoPolls::default();
            let closed = Arc::clone(&sink.closed);
            close_from_a_worker_with(spawner, LoggerTransport::from_sink(sink));
            assert!(closed.load(Ordering::SeqCst));
        });
    }
}

#[test]
fn a_queue_registered_as_a_sink_is_closed_while_a_clone_is_kept() {
    for spawner in [default_spawner(), single_threaded_spawner()] {
        finishes(move || {
            let transport = Slow {
                action: None,
                written: Arc::default(),
                closed: Arc::default(),
            };
            let closed = Arc::clone(&transport.closed);
            let queue = Queued::new(transport, &spawner, 8, OverflowPolicy::Block);
            close_from_a_worker_with(spawner, LoggerTransport::from_sink(queue.clone()));
            assert!(closed.load(Ordering::SeqCst));
            let late = queue.offer(FormattedEntry::new(LogInfo::new("info", "late"), None));
            assert!(matches!(late, Offer::Closed));
        });
    }
}

/// The sink is part of the close it would wait for.
#[test]
fn a_sink_that_closes_its_logger_from_close_does_not_wait_for_itself() {
    finishes(|| {
        let sink = TwoPolls::default();
        let (closed, own) = (Arc::clone(&sink.closed), Arc::clone(&sink.logger));
        let logger = Logger::builder()
            .transport(LoggerTransport::from_sink(sink))
            .build();
        let _ = own.set(logger.clone());
        logger.close();
        assert!(closed.load(Ordering::SeqCst));
    });
}

/// Forwards to `inner` the way the documentation recommends.
struct Forwarding(Logger);

impl Transport for Forwarding {
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        self.0.log(entry.info);
        Ok(())
    }
    async fn flush(&mut self) -> TransportResult<()> {
        self.0.flush_async().await;
        Ok(())
    }
    async fn close(self) -> TransportResult<()> {
        self.0.close_async().await;
        Ok(())
    }
}

#[test]
fn closing_the_outer_logger_waits_for_a_forwarded_close() {
    finishes(|| {
        let slow = Slow {
            action: None,
            written: Arc::default(),
            closed: Arc::default(),
        };
        let (written, closed) = (Arc::clone(&slow.written), Arc::clone(&slow.closed));
        let outer = Logger::builder()
            .transport(Forwarding(Logger::builder().transport(slow).build()))
            .build();
        for _ in 0..10 {
            outer.log(LogInfo::new("info", "x"));
        }
        outer.close();
        assert_eq!(*written.lock().unwrap(), 10);
        assert!(closed.load(Ordering::SeqCst));
    });
}
