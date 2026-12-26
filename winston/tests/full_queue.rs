//! Flush and close while the queue is full, with the worker on the caller's
//! thread or stalled.

mod common;

use common::{finishes, MockTransport};
use futures::FutureExt;
use logform::{FormattedEntry, LogInfo};
use std::future::Future;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use winston::{
    default_spawner, Fanout, Logger, LoggerTransport, Offer, OverflowPolicy, Queued, Sink, SpawnFn,
};
use winston_transport::{Medium, Transport, TransportResult};

/// Runs `body` on a current-thread runtime that also runs the workers, with a
/// logger whose queue is full. No worker has run when `body` starts.
fn with_a_full_queue<F: Future<Output = ()>>(
    body: impl FnOnce(Logger) -> F + Send + 'static,
) -> MockTransport {
    let transport = MockTransport::new();
    let probe = transport.clone();
    finishes(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        let spawner: SpawnFn = Arc::new(move |task| {
            handle.spawn(task);
        });
        let logger = Logger::builder().spawner(spawner).build();
        for transport in [transport, MockTransport::new()] {
            logger
                .add_transport(
                    LoggerTransport::new(transport)
                        .with_queue_capacity(2)
                        .with_overflow_policy(OverflowPolicy::Block),
                )
                .unwrap();
        }
        logger.log(LogInfo::new("info", "a"));
        logger.log(LogInfo::new("info", "b"));
        runtime.block_on(body(logger));
    });
    probe
}

#[test]
fn flush_async_finishes_when_the_worker_shares_the_thread() {
    let transport = with_a_full_queue(|logger| async move {
        logger.flush_async().await;
        // Dropping the last handle closes synchronously, which this thread
        // cannot wait for.
        std::mem::forget(logger);
    });
    assert_eq!(transport.log_count(), 2);
}

#[test]
fn close_async_finishes_when_the_worker_shares_the_thread() {
    let transport = with_a_full_queue(|logger| async move { logger.close_async().await });
    assert_eq!(transport.log_count(), 2);
}

/// Holds every write until released and counts flushes.
struct Gated {
    gate: Mutex<mpsc::Receiver<()>>,
    flushes: Arc<Mutex<usize>>,
}

impl Transport for Gated {
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
        let _ = self.gate.lock().unwrap().recv();
        Ok(())
    }

    async fn flush(&mut self) -> TransportResult<()> {
        *self.flushes.lock().unwrap() += 1;
        Ok(())
    }
}

struct GatedQueue {
    queue: Queued,
    release: mpsc::Sender<()>,
    flushes: Arc<Mutex<usize>>,
}

fn gated() -> GatedQueue {
    let (release, gate) = mpsc::channel();
    let flushes = Arc::new(Mutex::new(0));
    let transport = Gated {
        gate: Mutex::new(gate),
        flushes: Arc::clone(&flushes),
    };
    GatedQueue {
        queue: Queued::new(transport, &default_spawner(), 1, OverflowPolicy::Block),
        release,
        flushes,
    }
}

fn entry() -> FormattedEntry {
    FormattedEntry::new(LogInfo::new("info", "x"), None)
}

/// Stalls the worker in a write with the queue behind it full.
fn fill(queue: &Queued) {
    let start = Instant::now();
    let mut accepted = 0;
    while accepted < 2 {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "worker not started"
        );
        match queue.offer(entry()) {
            Offer::Accepted => accepted += 1,
            _ => std::thread::yield_now(),
        }
    }
}

fn eventually(what: &str, condition: impl Fn() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < Duration::from_secs(30), "{what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_full_queue_does_not_delay_a_siblings_flush() {
    finishes(|| {
        let (stalled, idle) = (gated(), gated());
        fill(&stalled.queue);
        let fanout = Fanout::new(vec![
            Arc::new(stalled.queue.clone()) as Arc<dyn Sink<FormattedEntry>>,
            Arc::new(idle.queue.clone()),
        ]);

        let mut flush = fanout.flush();
        assert!((&mut flush).now_or_never().is_none());
        eventually("the idle queue was not flushed", || {
            *idle.flushes.lock().unwrap() == 1
        });

        drop(stalled.release);
        futures::executor::block_on(flush);
        assert_eq!(*stalled.flushes.lock().unwrap(), 1);
    });
}

/// A caller that gives up on a stalled queue and tries again must not add a
/// message per attempt.
#[test]
fn abandoned_flushes_do_not_pile_up() {
    finishes(|| {
        let stalled = gated();
        fill(&stalled.queue);
        for _ in 0..100 {
            assert!(stalled.queue.flush().now_or_never().is_none());
        }

        // Queued before the release, or the worker could take an abandoned one.
        let mut last = stalled.queue.flush();
        assert!((&mut last).now_or_never().is_none());
        drop(stalled.release);
        futures::executor::block_on(last);
        assert_eq!(*stalled.flushes.lock().unwrap(), 1);
    });
}
