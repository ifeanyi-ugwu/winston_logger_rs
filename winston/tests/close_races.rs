//! Waiting for a close while other calls still use the logger.

mod common;

use common::finishes;
use futures::executor::block_on;
use logform::{FormattedEntry, LogInfo};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
#[cfg(feature = "async-log")]
use std::sync::mpsc;
use std::sync::{Arc, Barrier, OnceLock};
use winston::Logger;
#[cfg(feature = "async-log")]
use winston::LoggerTransport;
use winston_transport::{Medium, Transport, TransportResult};

type Action = Box<dyn FnOnce() + Send>;

/// Runs `on_log` before it writes its first entry, and reports its `close`.
#[derive(Default)]
struct Acting {
    on_log: Option<Action>,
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

    async fn close(self) -> TransportResult<()> {
        self.closed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

fn entry() -> LogInfo {
    LogInfo::new("info", "x")
}

/// A flush that read the routes before the worker closed them must not keep
/// their queues open while it waits for that close.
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

/// The suspended future belongs to the caller's own thread, so nothing can
/// finish it while the caller waits.
#[cfg(feature = "async-log")]
fn returns_with_a_suspended_log_async(wait: fn(&Logger)) -> (usize, bool) {
    use futures::FutureExt;
    finishes(move || {
        let (hand_over, handed_over) = mpsc::channel::<Logger>();
        let (started_tx, started) = mpsc::channel();
        let (ended_tx, ended) = mpsc::channel();
        let transport = Acting {
            on_log: Some(Box::new(move || {
                started_tx.send(()).unwrap();
                handed_over.recv().unwrap().close();
                ended_tx.send(()).unwrap();
            })),
            ..Default::default()
        };
        let (written, closed) = (
            Arc::clone(&transport.written),
            Arc::clone(&transport.closed),
        );
        let logger = Logger::builder().build();
        logger.add_transport(LoggerTransport::new(transport).with_queue_capacity(1));
        logger.log(entry());
        started.recv().unwrap();
        logger.log(entry());
        let mut suspended = Box::pin(logger.log_async(entry()));
        assert!((&mut suspended).now_or_never().is_none());
        hand_over.send(logger.clone()).unwrap();
        ended.recv().unwrap();

        wait(&logger);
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
        returns_with_a_suspended_log_async(|logger| logger.close()),
        (2, true)
    );
}

#[cfg(feature = "async-log")]
#[test]
fn close_async_returns_while_a_log_async_is_suspended() {
    assert_eq!(
        returns_with_a_suspended_log_async(|logger| block_on(logger.close_async())),
        (2, true)
    );
}

#[cfg(feature = "async-log")]
#[test]
fn flush_writes_accepted_entries_while_a_log_async_is_suspended() {
    let (written, _) = returns_with_a_suspended_log_async(|logger| logger.flush().unwrap());
    assert_eq!(written, 2);
}
