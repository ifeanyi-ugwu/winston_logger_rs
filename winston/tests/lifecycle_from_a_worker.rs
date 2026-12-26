//! Flushing and closing a logger from one of its own workers. The caller is the
//! thread that has to do the work, so it cannot wait for it.

mod common;

use common::finishes;
use logform::{FormattedEntry, LogInfo};
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;
use winston::{
    default_spawner, single_threaded_spawner, FlushError, Logger, LoggerTransport, SpawnFn,
    TransportHandle, WriteSink,
};
use winston_transport::{Medium, Transport, TransportResult};

type Seen = Arc<Mutex<Vec<String>>>;
type Action = Box<dyn FnOnce() + Send>;

/// Runs `action` while it writes its first entry, and reports its `close`.
struct Acting {
    action: Option<Action>,
    seen: Seen,
    closed: mpsc::Sender<()>,
}

impl Transport for Acting {
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        if let Some(action) = self.action.take() {
            action();
        }
        self.seen.lock().unwrap().push(entry.info.message);
        Ok(())
    }

    async fn close(self) -> TransportResult<()> {
        let _ = self.closed.send(());
        Ok(())
    }
}

/// Counts the flushes of a direct sink.
struct Flushes(Arc<AtomicUsize>);

impl io::Write for Flushes {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct Setup {
    logger: Logger,
    handles: Vec<TransportHandle>,
    /// What the acting transport and its sibling wrote.
    seen: [Seen; 2],
    closed: mpsc::Receiver<()>,
    direct_flushes: Arc<AtomicUsize>,
}

fn setup(spawner: SpawnFn, action: Action) -> Setup {
    let (closed_tx, closed) = mpsc::channel();
    let seen = [Seen::default(), Seen::default()];
    let direct_flushes = Arc::new(AtomicUsize::new(0));
    let logger = Logger::builder().spawner(spawner).build();
    let mut handles = Vec::new();
    for (action, seen) in [Some(action), None].into_iter().zip(&seen) {
        handles.push(
            logger
                .add_transport(Acting {
                    action,
                    seen: Arc::clone(seen),
                    closed: closed_tx.clone(),
                })
                .unwrap(),
        );
    }
    handles.push(
        logger
            .add_transport(LoggerTransport::from_sink(WriteSink::new(Flushes(
                Arc::clone(&direct_flushes),
            ))))
            .unwrap(),
    );
    Setup {
        logger,
        handles,
        seen,
        closed,
        direct_flushes,
    }
}

const ENTRIES: [&str; 3] = ["a", "b", "c"];

fn log_all(logger: &Logger) {
    for entry in ENTRIES {
        logger.log(LogInfo::new("info", entry));
    }
}

/// `end` receives the last handle of the logger, on a worker, with entries still
/// queued. Every entry must be written and every transport closed.
fn ends_cleanly(spawner: SpawnFn, end: fn(Logger, Vec<TransportHandle>)) {
    finishes(move || {
        let (hand_over, handed_over) = mpsc::channel::<(Logger, Vec<TransportHandle>)>();
        let action = Box::new(move || {
            let (logger, handles) = handed_over.recv().unwrap();
            end(logger, handles);
        });
        let setup = setup(spawner, action);
        log_all(&setup.logger);
        hand_over.send((setup.logger, setup.handles)).unwrap();

        let closed = (0..2)
            .filter(|_| setup.closed.recv_timeout(Duration::from_secs(30)).is_ok())
            .count();
        let seen = setup.seen.map(|seen| seen.lock().unwrap().clone());
        assert_eq!(seen, [ENTRIES, ENTRIES]);
        assert_eq!(closed, 2, "transports closed");
        assert!(setup.direct_flushes.load(Ordering::SeqCst) > 0);
    });
}

fn close(logger: Logger, _: Vec<TransportHandle>) {
    logger.close();
}

fn drop_last_handle(logger: Logger, _: Vec<TransportHandle>) {
    drop(logger);
}

fn remove_transports(logger: Logger, handles: Vec<TransportHandle>) {
    for handle in handles {
        assert!(logger.remove_transport(handle));
        assert!(logger.transport_stats(handle).is_none());
    }
    // Leaves only the removals to be observed.
    std::mem::forget(logger);
}

fn configure(logger: Logger, _: Vec<TransportHandle>) {
    logger.clear_transports();
    std::mem::forget(logger);
}

#[test]
fn close_drains_and_closes_every_transport() {
    ends_cleanly(default_spawner(), close);
}

#[test]
fn close_on_a_shared_worker_thread_does_too() {
    ends_cleanly(single_threaded_spawner(), close);
}

#[test]
fn dropping_the_last_handle_drains_and_closes_every_transport() {
    ends_cleanly(default_spawner(), drop_last_handle);
}

#[test]
fn dropping_the_last_handle_on_a_shared_worker_thread_does_too() {
    ends_cleanly(single_threaded_spawner(), drop_last_handle);
}

#[test]
fn remove_transport_drains_and_closes_the_transport() {
    ends_cleanly(default_spawner(), remove_transports);
}

#[test]
fn remove_transport_on_a_shared_worker_thread_does_too() {
    ends_cleanly(single_threaded_spawner(), remove_transports);
}

#[test]
fn configure_drains_and_closes_the_replaced_transports() {
    ends_cleanly(default_spawner(), configure);
}

#[test]
fn configure_on_a_shared_worker_thread_does_too() {
    ends_cleanly(single_threaded_spawner(), configure);
}

fn flush_is_refused(spawner: SpawnFn) {
    finishes(move || {
        let (hand_over, handed_over) = mpsc::channel::<Logger>();
        let (flushed, result) = mpsc::channel();
        let action = Box::new(move || {
            let logger = handed_over.recv().unwrap();
            flushed.send(logger.flush()).unwrap();
        });
        let setup = setup(spawner, action);
        log_all(&setup.logger);
        hand_over.send(setup.logger.clone()).unwrap();

        let result = result.recv_timeout(Duration::from_secs(30));
        setup.logger.close();
        let seen = setup.seen.map(|seen| seen.lock().unwrap().clone());
        assert_eq!(seen, [ENTRIES, ENTRIES]);
        assert_eq!(result.expect("flush returned"), Err(FlushError::Delivering));
    });
}

#[test]
fn flush_returns_an_error_and_loses_nothing() {
    flush_is_refused(default_spawner());
}

#[test]
fn flush_on_a_shared_worker_thread_does_too() {
    flush_is_refused(single_threaded_spawner());
}
