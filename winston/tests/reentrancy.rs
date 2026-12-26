//! Transports and writers that log while they deliver an entry, as an HTTP
//! client that emits `tracing` events does.

mod common;

use common::finishes;
use logform::{FormattedEntry, LogInfo};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, Mutex, OnceLock};
use std::thread;
use winston::{
    default_spawner, pooled_spawner, single_threaded_spawner, Logger, LoggerTransport,
    OverflowPolicy, SpawnFn, WriteSink,
};
use winston_transport::{Medium, Transport, TransportResult};

/// The logger an output path logs into, set once the logger exists.
type Target = Arc<OnceLock<Logger>>;

const NESTED: usize = 3;

fn log_nested(target: &Target) {
    for i in 0..NESTED {
        target
            .get()
            .unwrap()
            .log(LogInfo::new("info", format!("nested-{i}")));
    }
}

/// Logs into `target` while it writes an entry named "outer".
#[derive(Clone)]
struct Chatty {
    target: Target,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Chatty {
    fn new() -> Self {
        Self {
            target: Target::default(),
            seen: Arc::default(),
        }
    }

    fn logger(&self, spawner: SpawnFn) -> Logger {
        let logger = Logger::builder().spawner(spawner).build();
        logger
            .add_transport(
                LoggerTransport::new(self.clone())
                    .with_queue_capacity(1)
                    .with_overflow_policy(OverflowPolicy::Block),
            )
            .unwrap();
        logger
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

impl Transport for Chatty {
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        if entry.info.message == "outer" {
            log_nested(&self.target);
        }
        self.seen.lock().unwrap().push(entry.info.message);
        Ok(())
    }
}

fn a_worker_logs_into_its_own_full_queue(spawner: SpawnFn) {
    let transport = Chatty::new();
    let probe = transport.clone();
    finishes(move || {
        let logger = transport.logger(spawner);
        transport.target.set(logger.clone()).unwrap();

        logger.log(LogInfo::new("info", "outer"));
        logger.flush().unwrap();
        logger.log(LogInfo::new("info", "after"));
        logger.close();
    });
    let seen = probe.seen();
    assert_eq!(seen.first().map(String::as_str), Some("outer"), "{seen:?}");
    assert_eq!(seen.last().map(String::as_str), Some("after"), "{seen:?}");
}

#[test]
fn a_worker_logging_into_its_own_full_queue_does_not_wait_on_itself() {
    a_worker_logs_into_its_own_full_queue(default_spawner());
}

#[test]
fn the_same_holds_on_a_single_threaded_spawner() {
    a_worker_logs_into_its_own_full_queue(single_threaded_spawner());
}

#[test]
fn the_same_holds_on_a_pooled_spawner() {
    a_worker_logs_into_its_own_full_queue(pooled_spawner(2));
}

#[test]
fn an_entry_a_worker_cannot_queue_is_counted_as_dropped() {
    let stats = finishes(|| {
        let transport = Chatty::new();
        let logger = Logger::builder().build();
        let handle = logger
            .add_transport(
                LoggerTransport::new(transport.clone())
                    .with_queue_capacity(1)
                    .with_overflow_policy(OverflowPolicy::Block),
            )
            .unwrap();
        transport.target.set(logger.clone()).unwrap();

        logger.log(LogInfo::new("info", "outer"));
        logger.flush().unwrap();
        logger.transport_stats(handle).unwrap()
    });
    // The flush can take the only free slot first.
    let nested_written = stats.dispatched_total - 1;
    assert_eq!(nested_written + stats.dropped_total, NESTED as u64);
    assert!(stats.dropped_total >= NESTED as u64 - 1, "{stats:?}");
}

/// Neither worker is logging into its own queue, so a check against the
/// transport's own mailbox misses this.
#[test]
fn two_workers_on_one_thread_can_log_into_each_other() {
    let (a, b) = (Chatty::new(), Chatty::new());
    let (seen_a, seen_b) = (a.clone(), b.clone());
    finishes(move || {
        let spawner = single_threaded_spawner();
        let logger_a = a.logger(Arc::clone(&spawner));
        let logger_b = b.logger(spawner);
        a.target.set(logger_b.clone()).unwrap();
        b.target.set(logger_a.clone()).unwrap();

        logger_a.log(LogInfo::new("info", "outer"));
        logger_b.log(LogInfo::new("info", "outer"));
        logger_a.flush().unwrap();
        logger_b.flush().unwrap();
    });
    assert!(seen_a.seen().contains(&"outer".to_string()));
    assert!(seen_b.seen().contains(&"outer".to_string()));
}

/// A writer that logs once into `target` from `write`, and once from `flush`.
struct ChattyWriter {
    target: Target,
    out: Arc<Mutex<Vec<u8>>>,
    in_write: AtomicBool,
    in_flush: AtomicBool,
    /// Holds the first write until another thread is inside one too.
    meet: Option<Arc<Barrier>>,
}

impl ChattyWriter {
    fn new(target: &Target, out: &Arc<Mutex<Vec<u8>>>) -> Self {
        Self {
            target: Arc::clone(target),
            out: Arc::clone(out),
            in_write: AtomicBool::new(true),
            in_flush: AtomicBool::new(true),
            meet: None,
        }
    }
}

impl io::Write for ChattyWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.in_write.swap(false, Ordering::Relaxed) {
            if let Some(meet) = &self.meet {
                meet.wait();
            }
            log_nested(&self.target);
        }
        self.out.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.in_flush.swap(false, Ordering::Relaxed) {
            log_nested(&self.target);
        }
        Ok(())
    }
}

#[test]
fn a_direct_writer_can_log_into_its_own_logger() {
    let out = Arc::<Mutex<Vec<u8>>>::default();
    let writer_out = Arc::clone(&out);
    let (after_log, after_flush) = finishes(move || {
        let target = Target::default();
        let logger = Logger::builder().build();
        let handle = logger
            .add_transport(LoggerTransport::from_sink(WriteSink::new(
                ChattyWriter::new(&target, &writer_out),
            )))
            .unwrap();
        target.set(logger.clone()).unwrap();

        logger.log(LogInfo::new("info", "outer"));
        let after_log = logger.transport_stats(handle).unwrap();
        logger.flush().unwrap();
        (after_log, logger.transport_stats(handle).unwrap())
    });
    let out = String::from_utf8(out.lock().unwrap().clone()).unwrap();
    assert_eq!(out.lines().count(), 1, "{out:?}");
    assert!(out.contains("outer"), "{out:?}");
    assert_eq!(after_log.dispatched_total, 1);
    assert_eq!(after_log.failed_total, NESTED as u64);
    assert_eq!(after_flush.failed_total, 2 * NESTED as u64);
}

/// Two threads are each inside one writer and log to both, so waiting for the
/// other writer would deadlock.
#[test]
fn direct_writers_on_two_threads_can_log_into_each_other() {
    finishes(|| {
        let (target_a, target_b) = (Target::default(), Target::default());
        let meet = Arc::new(Barrier::new(2));
        let sink = |target: &Target| {
            let mut writer = ChattyWriter::new(target, &Arc::default());
            writer.meet = Some(Arc::clone(&meet));
            Logger::builder()
                .transport(LoggerTransport::from_sink(WriteSink::new(writer)))
                .build()
        };
        let (a, b) = (sink(&target_a), sink(&target_b));
        target_a.set(b.clone()).unwrap();
        target_b.set(a.clone()).unwrap();

        let other = thread::spawn(move || b.log(LogInfo::new("info", "outer")));
        a.log(LogInfo::new("info", "outer"));
        other.join().unwrap();
    });
}

/// The queue's worker can itself need the writer this thread holds.
#[test]
fn a_direct_writer_does_not_wait_for_room_in_a_queue() {
    finishes(|| {
        let target = Target::default();
        // The worker is never polled, so the queue stays full.
        let queue = Logger::builder()
            .spawner(Arc::new(std::mem::forget))
            .build();
        let handle = queue
            .add_transport(
                LoggerTransport::new(common::MockTransport::new()).with_queue_capacity(1),
            )
            .unwrap();
        target.set(queue.clone()).unwrap();
        let direct = Logger::builder()
            .transport(LoggerTransport::from_sink(WriteSink::new(
                ChattyWriter::new(&target, &Arc::default()),
            )))
            .build();

        direct.log(LogInfo::new("info", "outer"));

        let stats = queue.transport_stats(handle).unwrap();
        assert_eq!(stats.dispatched_total, 1);
        assert_eq!(stats.dropped_total, NESTED as u64 - 1);
        // Dropping it would wait for the worker that never runs.
        std::mem::forget(queue);
        std::mem::forget(target);
    });
}

/// The writer is still inside its own sink after the write to the other one.
#[test]
fn a_direct_writer_can_log_into_another_writer_and_then_into_its_own() {
    struct Both {
        other: Logger,
        own: Target,
        first: bool,
    }
    impl io::Write for Both {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if std::mem::take(&mut self.first) {
                self.other.log(LogInfo::new("info", "to the other"));
                self.own
                    .get()
                    .unwrap()
                    .log(LogInfo::new("info", "to itself"));
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    finishes(|| {
        let other = Logger::builder().build();
        let to_other = other
            .add_transport(LoggerTransport::from_sink(WriteSink::new(io::sink())))
            .unwrap();
        let own = Target::default();
        let logger = Logger::builder().build();
        let to_own = logger
            .add_transport(LoggerTransport::from_sink(WriteSink::new(Both {
                other: other.clone(),
                own: Arc::clone(&own),
                first: true,
            })))
            .unwrap();
        own.set(logger.clone()).unwrap();

        logger.log(LogInfo::new("info", "outer"));

        let stats = |logger: &Logger, handle| logger.transport_stats(handle).unwrap();
        assert_eq!(stats(&other, to_other).dispatched_total, 1);
        assert_eq!(stats(&logger, to_own).dispatched_total, 1);
        assert_eq!(stats(&logger, to_own).failed_total, 1);
    });
}
