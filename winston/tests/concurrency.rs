mod common;

use common::MockTransport;
use logform::{FinalizeExt, LogInfo};
use std::sync::{Arc, Barrier};
use std::thread;
use winston::{
    default_spawner, BackpressureEvent, Logger, LoggerTransport, Offer, OverflowPolicy, Queued,
    Sink,
};
use winston_transport::{FormattedEntry, Medium, Transport, TransportResult};

const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

#[test]
fn test_concurrent_logging() {
    let transport = MockTransport::new();
    let logger = Arc::new(Logger::builder().transport(transport.clone()).build());

    let num_threads = 10;
    let messages_per_thread = 100;
    let barrier = Arc::new(Barrier::new(num_threads));

    let handles: Vec<_> = (0..num_threads)
        .map(|thread_id| {
            let logger = Arc::clone(&logger);
            let barrier = Arc::clone(&barrier);

            thread::spawn(move || {
                // Wait for all threads to be ready
                barrier.wait();

                for i in 0..messages_per_thread {
                    logger.log(LogInfo::new(
                        "info",
                        format!("Thread {} - Message {}", thread_id, i),
                    ));
                }
            })
        })
        .collect();

    for handle in handles {
        handle.join().unwrap();
    }

    logger.flush().unwrap();

    assert_eq!(
        transport.log_count(),
        num_threads * messages_per_thread,
        "All messages should be logged"
    );
}

#[test]
fn test_concurrent_add_remove_transport() {
    let logger = Arc::new(Logger::builder().build());
    let num_threads = 5;

    let handles: Vec<_> = (0..num_threads)
        .map(|_| {
            let logger = Arc::clone(&logger);

            thread::spawn(move || {
                let transport = MockTransport::new();

                // Add transport
                let transport_handle = logger.add_transport(transport.clone()).unwrap();

                // Log some messages
                for i in 0..10 {
                    logger.log(LogInfo::new("info", format!("Message {}", i)));
                }

                logger.flush().unwrap();

                // Remove transport
                logger.remove_transport(transport_handle);
            })
        })
        .collect();

    for handle in handles {
        handle.join().unwrap();
    }

    // Logger should still be functional
    let final_transport = MockTransport::new();
    logger.add_transport(final_transport.clone()).unwrap();
    logger.log(LogInfo::new("info", "Final message"));
    logger.flush().unwrap();

    assert_eq!(final_transport.log_count(), 1);
}

#[test]
fn test_concurrent_configure() {
    let logger = Arc::new(Logger::builder().build());
    let transport = MockTransport::new();
    //logger.add_transport(transport.clone());

    let num_threads = 5;
    let handles: Vec<_> = (0..num_threads)
        .map(|thread_id| {
            let logger = Arc::clone(&logger);

            thread::spawn(move || {
                // Reconfigure
                logger.configure(winston::LoggerOptions::new().level("debug"));

                // Log message
                logger.log(LogInfo::new("debug", format!("Thread {}", thread_id)));
            })
        })
        .collect();

    for handle in handles {
        handle.join().unwrap();
    }

    logger.add_transport(transport.clone()).unwrap();

    logger.flush().unwrap();

    // Logger should still work after concurrent reconfiguration
    assert!(transport.log_count() > 0);
}

#[test]
fn test_logging_non_blocking() {
    let transport = MockTransport::with_delay(std::time::Duration::from_millis(100));
    let logger = Logger::builder().transport(transport.clone()).build();

    let num_messages = 10;
    let start = std::time::Instant::now();

    for i in 0..num_messages {
        logger.log(LogInfo::new("info", format!("Message {}", i)));
    }

    let enqueue_time = start.elapsed();

    // Enqueueing should be much faster than synchronous processing would be
    let synchronous_time = std::time::Duration::from_millis(100) * num_messages;
    assert!(
        enqueue_time < synchronous_time / 5,
        "Enqueueing should be non-blocking and fast"
    );

    logger.flush().unwrap();
    assert_eq!(transport.log_count(), num_messages as usize);
}

#[test]
fn test_flush_waits_for_processing() {
    let transport = MockTransport::with_delay(std::time::Duration::from_millis(50));
    let logger = Logger::builder().transport(transport.clone()).build();

    for i in 0..5 {
        logger.log(LogInfo::new("info", format!("Message {}", i)));
    }

    // Before flush, logs might not be processed yet
    let count_before = transport.log_count();

    logger.flush().unwrap();

    // After flush, all logs should be processed
    assert_eq!(transport.log_count(), 5);
    assert!(transport.log_count() >= count_before);
}

#[test]
fn test_close_from_multiple_threads() {
    let logger = Arc::new(Logger::builder().transport(MockTransport::new()).build());

    let handles: Vec<_> = (0..3)
        .map(|_| {
            let logger = Arc::clone(&logger);
            thread::spawn(move || {
                logger.close();
            })
        })
        .collect();

    for handle in handles {
        handle.join().unwrap();
    }

    // Logger should handle concurrent close calls gracefully
}

#[test]
fn test_concurrent_query() {
    let transport = MockTransport::new();
    let logger = Arc::new(
        Logger::builder()
            .format(logform::timestamp().into_pipeline())
            .queryable_transport(transport)
            .build(),
    );

    // Log some messages
    for i in 0..20 {
        logger.log(
            LogInfo::new("info", format!("Message {}", i)), //.with_meta("timestamp", chrono::Utc::now().to_rfc3339()),
        );
    }
    logger.flush().unwrap();

    // Query from multiple threads
    let handles: Vec<_> = (0..5)
        .map(|_| {
            let logger = Arc::clone(&logger);
            thread::spawn(move || {
                let query = winston::LogQuery::new();
                common::query_blocking(&logger, &query).unwrap()
            })
        })
        .collect();

    for handle in handles {
        let results = handle.join().unwrap();
        assert_eq!(results.len(), 20);
    }
}

/// A transport whose `close` waits, to hold a queue in the middle of closing.
struct SlowClose {
    closing: std::sync::mpsc::Sender<()>,
    release: futures::channel::oneshot::Receiver<()>,
}

impl Transport for SlowClose {
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, _entry: FormattedEntry) -> TransportResult<()> {
        Ok(())
    }

    async fn close(self) -> TransportResult<()> {
        self.closing.send(()).unwrap();
        let _ = self.release.await;
        Ok(())
    }
}

/// A logger flush can still hold a transport that is being removed.
#[test]
fn a_flush_during_a_close_returns() {
    let (closing, is_closing) = std::sync::mpsc::channel();
    let (release, released) = futures::channel::oneshot::channel();
    let transport = SlowClose {
        closing,
        release: released,
    };
    let queue = Queued::new(transport, &default_spawner(), 8, OverflowPolicy::Block);

    let closer = queue.clone();
    let close = thread::spawn(move || futures::executor::block_on(closer.close()));
    is_closing.recv_timeout(TIMEOUT).expect("close started");

    let (done, flushed) = std::sync::mpsc::channel();
    let flusher = queue.clone();
    thread::spawn(move || {
        futures::executor::block_on(flusher.flush());
        done.send(()).unwrap();
    });
    // Lets the flush reach the queue while the worker is still inside `close`.
    thread::sleep(std::time::Duration::from_millis(100));
    release.send(()).unwrap();

    flushed.recv_timeout(TIMEOUT).expect("flush returned");
    close.join().unwrap();
}

#[test]
fn a_closing_queue_refuses_entries_and_does_not_count_them() {
    let (closing, is_closing) = std::sync::mpsc::channel();
    let (release, released) = futures::channel::oneshot::channel();
    let transport = SlowClose {
        closing,
        release: released,
    };
    let queue = Queued::new(transport, &default_spawner(), 8, OverflowPolicy::Block);

    let closer = queue.clone();
    let close = thread::spawn(move || futures::executor::block_on(closer.close()));
    is_closing.recv_timeout(TIMEOUT).expect("close started");

    let offer = queue.offer(FormattedEntry::new(LogInfo::new("info", "late"), None));
    release.send(()).unwrap();
    close.join().unwrap();

    assert!(matches!(offer, Offer::Closed));
    assert_eq!(queue.stats().dispatched_total, 0);
}

/// The interleaving is left to the scheduler, so a regression shows up as a
/// frequent failure rather than a certain one.
#[test]
fn backpressure_events_alternate_under_concurrent_producers() {
    struct Null;
    impl Transport for Null {
        const MEDIUM: Medium = Medium::Local;

        async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
            Ok(())
        }
    }

    let logger = Logger::builder().build();
    let mut events = logger.subscribe_backpressure();
    logger
        .add_transport(
            LoggerTransport::new(Null)
                .with_queue_capacity(1)
                .with_overflow_policy(OverflowPolicy::DropNewest),
        )
        .unwrap();

    let producers = 4;
    let barrier = Barrier::new(producers);
    thread::scope(|scope| {
        for _ in 0..producers {
            scope.spawn(|| {
                barrier.wait();
                for _ in 0..20_000 {
                    logger.log(LogInfo::new("info", "x"));
                }
            });
        }
    });

    let mut seen = 0;
    while let Ok(Some(event)) = events.try_next() {
        let saturated = matches!(event, BackpressureEvent::Saturated { .. });
        assert_eq!(
            saturated,
            seen % 2 == 0,
            "event {seen} is out of order: {event:?}"
        );
        seen += 1;
    }
    assert!(seen > 0, "the queue never filled");
}
