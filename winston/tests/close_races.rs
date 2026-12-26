//! Waiting for a close while other calls still use the logger, and from inside
//! the close itself.

mod common;

use common::finishes;
use futures::executor::block_on;
use futures::future::BoxFuture;
use logform::{FormattedEntry, LogInfo};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Barrier, OnceLock};
use std::task::Poll;
use winston::{FlushError, Logger, LoggerTransport, Offer, Sink};
use winston_transport::{
    DynQueryHandle, DynQuerySource, LogQuery, Medium, QuerySource, Queryable, Transport,
    TransportResult,
};

type Action = Box<dyn FnOnce() + Send>;

/// Runs `on_log` before it writes its first entry, and `on_close` in `close`.
#[derive(Default)]
struct Acting {
    on_log: Option<Action>,
    on_close: Option<Action>,
    written: Arc<AtomicUsize>,
    closed: Arc<AtomicBool>,
}

impl Transport for Acting {
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
        if let Some(action) = self.on_log.take() {
            action();
        }
        self.written.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn close(mut self) -> TransportResult<()> {
        if let Some(action) = self.on_close.take() {
            action();
        }
        self.closed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

fn entry() -> LogInfo {
    LogInfo::new("info", "x")
}

/// The flushes start while the worker closes the logger, so some read the routes
/// before that and some after.
#[test]
fn a_flush_that_races_a_workers_close_returns() {
    const FLUSHERS: usize = 6;
    finishes(|| {
        for round in 0..3_000 {
            let start = Arc::new(Barrier::new(FLUSHERS + 1));
            let own = Arc::new(OnceLock::<Logger>::new());
            let (closing, begin) = (Arc::clone(&own), Arc::clone(&start));
            let transport = Acting {
                on_log: Some(Box::new(move || {
                    begin.wait();
                    for _ in 0..round % 200 {
                        std::hint::spin_loop();
                    }
                    closing.get().unwrap().close();
                })),
                ..Default::default()
            };
            let written = Arc::clone(&transport.written);
            let logger = Logger::builder().transport(transport).build();
            let _ = own.set(logger.clone());
            for _ in 0..5 {
                logger.log(entry());
            }
            let flushers: Vec<_> = (0..FLUSHERS)
                .map(|i| {
                    let (logger, start) = (logger.clone(), Arc::clone(&start));
                    std::thread::spawn(move || {
                        start.wait();
                        match i % 2 {
                            0 => logger.flush().unwrap(),
                            _ => block_on(logger.flush_async()),
                        }
                    })
                })
                .collect();
            for flusher in flushers {
                flusher.join().unwrap();
            }
            assert_eq!(written.load(Ordering::SeqCst), 5);
        }
    });
}

/// Calls `wait` when the worker has closed the logger with one entry still
/// queued. The worker goes on when `wait` drops the sender.
///
/// The suspended future belongs to the caller's own thread, so nothing can
/// finish it while the caller waits.
#[cfg(feature = "async-log")]
fn returns_with_a_suspended_log_async(
    wait: fn(&Logger, mpsc::Sender<std::convert::Infallible>),
) -> (usize, bool) {
    use futures::FutureExt;
    finishes(move || {
        let (hand_over, handed_over) = mpsc::channel::<Logger>();
        let (started_tx, started) = mpsc::channel();
        let (ended_tx, ended) = mpsc::channel();
        let (hold_worker, held) = mpsc::channel();
        let transport = Acting {
            on_log: Some(Box::new(move || {
                started_tx.send(()).unwrap();
                handed_over.recv().unwrap().close();
                ended_tx.send(()).unwrap();
                assert!(held.recv().is_err());
            })),
            ..Default::default()
        };
        let (written, closed) = (
            Arc::clone(&transport.written),
            Arc::clone(&transport.closed),
        );
        let logger = Logger::builder().build();
        logger
            .add_transport(LoggerTransport::new(transport).with_queue_capacity(1))
            .unwrap();
        logger.log(entry());
        started.recv().unwrap();
        logger.log(entry());
        let mut suspended = Box::pin(logger.log_async(entry()));
        assert!((&mut suspended).now_or_never().is_none());
        hand_over.send(logger.clone()).unwrap();
        ended.recv().unwrap();

        wait(&logger, hold_worker);
        let seen = (
            written.load(Ordering::SeqCst),
            closed.load(Ordering::SeqCst),
        );
        drop(suspended);
        seen
    })
}

#[cfg(feature = "async-log")]
#[test]
fn close_returns_while_a_log_async_is_suspended() {
    assert_eq!(
        returns_with_a_suspended_log_async(|logger, hold_worker| {
            drop(hold_worker);
            logger.close();
        }),
        (2, true)
    );
}

#[cfg(feature = "async-log")]
#[test]
fn close_async_returns_while_a_log_async_is_suspended() {
    assert_eq!(
        returns_with_a_suspended_log_async(|logger, hold_worker| {
            drop(hold_worker);
            block_on(logger.close_async());
        }),
        (2, true)
    );
}

#[cfg(feature = "async-log")]
#[test]
fn flush_writes_accepted_entries_while_a_log_async_is_suspended() {
    use futures::FutureExt;
    let (written, _) = returns_with_a_suspended_log_async(|logger, hold_worker| {
        let mut flush = Box::pin(logger.flush_async());
        assert!((&mut flush).now_or_never().is_none());
        drop(hold_worker);
        block_on(flush);
    });
    assert_eq!(written, 2);
}

#[cfg(feature = "async-log")]
#[test]
fn every_refused_log_async_returns_while_the_transport_is_closing() {
    finishes(|| {
        let (started_tx, started) = mpsc::channel();
        let (let_log, may_log) = mpsc::channel::<()>();
        let (let_close, may_close) = mpsc::channel::<()>();
        let transport = Acting {
            on_log: Some(Box::new(move || {
                started_tx.send(()).unwrap();
                may_log.recv().unwrap();
            })),
            on_close: Some(Box::new(move || may_close.recv().unwrap())),
            ..Default::default()
        };
        let logger = Logger::builder()
            .transport(LoggerTransport::new(transport).with_queue_capacity(1))
            .build();
        logger.log(entry());
        started.recv().unwrap();
        logger.log(entry());
        let mut waiting = futures::future::join_all((0..32).map(|_| logger.log_async(entry())));
        assert!(futures::FutureExt::now_or_never(&mut waiting).is_none());

        let closer = std::thread::spawn({
            let logger = logger.clone();
            move || logger.close()
        });
        let_log.send(()).unwrap();
        block_on(waiting);

        let_close.send(()).unwrap();
        closer.join().unwrap();
    });
}

struct Unanswered;

impl DynQueryHandle for Unanswered {
    fn query(&self, _: &LogQuery) -> TransportResult<Box<dyn DynQuerySource>> {
        Ok(Box::new(Unanswered))
    }
}

impl QuerySource for Unanswered {
    async fn next(&mut self) -> TransportResult<Option<LogInfo>> {
        futures::future::pending().await
    }
}

impl Queryable for Acting {
    fn query_handle(&self) -> Box<dyn DynQueryHandle> {
        Box::new(Unanswered)
    }
}

/// Nobody waits for the close, so the queue ends when its last sender is gone.
#[test]
fn a_running_query_does_not_keep_a_closed_transport_open() {
    finishes(|| {
        let (hand_over, handed_over) = mpsc::channel::<Logger>();
        let (closed_tx, closed) = mpsc::channel();
        let transport = Acting {
            on_log: Some(Box::new(move || handed_over.recv().unwrap().close())),
            on_close: Some(Box::new(move || closed_tx.send(()).unwrap())),
            ..Default::default()
        };
        let logger = Logger::builder()
            .transport(LoggerTransport::queryable(transport))
            .build();
        let options = LogQuery::new();
        let mut query = Box::pin(logger.query(&options));
        assert!(futures::FutureExt::now_or_never(&mut query).is_none());
        logger.log(entry());
        hand_over.send(logger.clone()).unwrap();
        closed.recv().unwrap();
    });
}

/// Runs `on_close` in the second poll of `close`.
struct TwoPolls<F> {
    on_close: F,
}

impl<F> Sink<FormattedEntry> for TwoPolls<F>
where
    F: Fn() -> BoxFuture<'static, ()> + Send + Sync,
{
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
                    return Poll::Ready(());
                }
                cx.waker().wake_by_ref();
                Poll::Pending
            })
            .await;
            (self.on_close)().await;
        })
    }
}

/// Lets a worker close a logger that has `transport` and `extra`, then closes
/// it from this thread.
fn close_after_a_worker(on_close: Option<Action>, extra: Option<LoggerTransport>) {
    let (hand_over, handed_over) = mpsc::channel::<Logger>();
    let (ended_tx, ended) = mpsc::channel();
    let logger = Logger::builder().build();
    logger
        .add_transport(Acting {
            on_log: Some(Box::new(move || {
                handed_over.recv().unwrap().close();
                ended_tx.send(()).unwrap();
            })),
            on_close,
            ..Default::default()
        })
        .unwrap();
    if let Some(extra) = extra {
        logger.add_transport(extra).unwrap();
    }
    logger.log(entry());
    hand_over.send(logger.clone()).unwrap();
    ended.recv().unwrap();
    logger.close();
}

#[test]
fn a_transport_that_panics_in_close_does_not_hold_up_the_waiter() {
    finishes(|| close_after_a_worker(Some(Box::new(|| panic!("transport close"))), None));
}

#[test]
fn a_direct_sink_that_panics_in_close_does_not_hold_up_the_waiter() {
    finishes(|| {
        let sink = TwoPolls {
            on_close: || panic!("sink close"),
        };
        close_after_a_worker(None, Some(LoggerTransport::from_sink(sink)));
    });
}

/// Closes its own logger from the worker, then awaits it.
struct ClosesAndAwaits(Arc<OnceLock<Logger>>, Arc<AtomicUsize>);

impl Transport for ClosesAndAwaits {
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
        let logger = self.0.get().unwrap();
        logger.close();
        logger.flush_async().await;
        logger.close_async().await;
        self.1.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn a_transport_that_awaits_its_own_closing_logger_goes_on() {
    finishes(|| {
        let own = Arc::new(OnceLock::new());
        let written = Arc::new(AtomicUsize::new(0));
        let transport = ClosesAndAwaits(Arc::clone(&own), Arc::clone(&written));
        let logger = Logger::builder().transport(transport).build();
        let _ = own.set(logger.clone());
        logger.log(entry());
        logger.close();
        assert_eq!(written.load(Ordering::SeqCst), 1);
    });
}

/// Closes a logger whose sink runs `inside` in its own `close`.
fn from_inside_a_sinks_close(inside: fn(Logger) -> BoxFuture<'static, ()>) {
    finishes(move || {
        let own = Arc::new(OnceLock::<Logger>::new());
        let finished = Arc::new(AtomicBool::new(false));
        let (logger_of, done) = (Arc::clone(&own), Arc::clone(&finished));
        let sink = TwoPolls {
            on_close: move || -> BoxFuture<'static, ()> {
                let (logger, done) = (logger_of.get().unwrap().clone(), Arc::clone(&done));
                Box::pin(async move {
                    inside(logger).await;
                    done.store(true, Ordering::SeqCst);
                })
            },
        };
        let logger = Logger::builder()
            .transport(LoggerTransport::from_sink(sink))
            .build();
        let _ = own.set(logger.clone());
        logger.close();
        assert!(finished.load(Ordering::SeqCst));
    });
}

#[test]
fn a_sink_that_awaits_its_logger_from_close_does_not_wait_for_itself() {
    from_inside_a_sinks_close(|logger| {
        Box::pin(async move {
            logger.flush_async().await;
            logger.close_async().await;
        })
    });
}

#[test]
fn a_sink_that_flushes_its_logger_from_close_is_refused() {
    from_inside_a_sinks_close(|logger| {
        Box::pin(async move { assert_eq!(logger.flush(), Err(FlushError::Delivering)) })
    });
}
