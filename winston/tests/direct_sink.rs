mod common;

use common::MockTransport;
use futures::future::BoxFuture;
use logform::{FormattedEntry, LogInfo};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use winston::{
    default_spawner, Fanout, Logger, LoggerTransport, Offer, OverflowPolicy, Queued, Sink,
    WriteSink,
};

#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Vec<u8>>>);

impl io::Write for Shared {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Shared {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

#[test]
fn direct_route_writes_before_log_returns() {
    let out = Shared::default();
    let logger = Logger::builder()
        .transport(LoggerTransport::from_sink(WriteSink::new(out.clone())))
        .build();

    logger.log(LogInfo::new("info", "right away"));

    assert!(out.text().contains("right away"), "{:?}", out.text());
}

#[test]
fn direct_route_honours_level_and_counts_dispatches() {
    let out = Shared::default();
    let transport = LoggerTransport::from_sink(WriteSink::new(out.clone())).with_level("warn");
    let logger = Logger::builder().build();
    let handle = logger.add_transport(transport).unwrap();

    logger.log(LogInfo::new("info", "skipped"));
    logger.log(LogInfo::new("error", "kept"));

    assert_eq!(out.text().lines().count(), 1);
    assert_eq!(logger.transport_stats(handle).unwrap().dispatched_total, 1);
}

#[test]
fn direct_route_counts_failed_writes() {
    struct Broken;
    impl io::Write for Broken {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("closed pipe"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let logger = Logger::builder().build();
    let handle = logger
        .add_transport(LoggerTransport::from_sink(WriteSink::new(Broken)))
        .unwrap();

    logger.log(LogInfo::new("info", "lost"));

    assert_eq!(logger.transport_stats(handle).unwrap().failed_total, 1);
}

#[test]
fn closing_the_logger_closes_a_direct_route_without_hanging() {
    let out = Shared::default();
    let logger = Logger::builder()
        .transport(LoggerTransport::from_sink(WriteSink::new(out.clone())))
        .build();
    logger.log(LogInfo::new("info", "x"));
    logger.close();
    logger.log(LogInfo::new("info", "after"));
    assert_eq!(out.text().lines().count(), 1);
}

#[test]
fn a_fanout_of_closed_sinks_does_not_count_a_dispatch() {
    let spawner = default_spawner();
    let queue = Queued::new(MockTransport::new(), &spawner, 8, OverflowPolicy::Block);
    futures::executor::block_on(queue.close());
    let fanout = Fanout::new(vec![Arc::new(queue) as Arc<dyn Sink<FormattedEntry>>]);
    let logger = Logger::builder().build();
    let handle = logger
        .add_transport(LoggerTransport::from_sink(fanout))
        .unwrap();

    logger.log(LogInfo::new("info", "taken by no child"));

    assert_eq!(logger.transport_stats(handle).unwrap().dispatched_total, 0);
}

struct PanicsInClose {
    /// Panic in `close` itself, not in the future it returns.
    at_once: bool,
}

impl Sink<FormattedEntry> for PanicsInClose {
    fn offer(&self, _: FormattedEntry) -> Offer {
        Offer::Accepted
    }
    fn flush(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        if self.at_once {
            panic!("sink close");
        }
        Box::pin(async { panic!("sink close") })
    }
}

struct Closes(Arc<AtomicBool>);

impl Sink<FormattedEntry> for Closes {
    fn offer(&self, _: FormattedEntry) -> Offer {
        Offer::Accepted
    }
    fn flush(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        self.0.store(true, Ordering::SeqCst);
        Box::pin(async {})
    }
}

#[test]
fn a_direct_sink_that_panics_in_close_is_still_removed() {
    common::finishes(|| {
        for at_once in [false, true] {
            let logger = Logger::builder().build();
            let handle = logger
                .add_transport(LoggerTransport::from_sink(PanicsInClose { at_once }))
                .unwrap();

            assert!(logger.remove_transport(handle));
            assert!(logger.transport_stats(handle).is_none());
        }
    });
}

#[test]
fn a_direct_sink_that_panics_in_close_leaves_the_others_closed() {
    common::finishes(|| {
        for at_once in [false, true] {
            let closed = Arc::new(AtomicBool::new(false));
            let logger = Logger::builder()
                .transport(LoggerTransport::from_sink(PanicsInClose { at_once }))
                .transport(LoggerTransport::from_sink(Closes(Arc::clone(&closed))))
                .build();

            logger.close();

            assert!(closed.load(Ordering::SeqCst));
        }
    });
}

/// Panics in `flush` and in `close`.
struct PanicsInFlushAndClose {
    /// Panic in the method itself, not in the future it returns.
    at_once: bool,
}

impl PanicsInFlushAndClose {
    fn fail(&self) -> BoxFuture<'_, ()> {
        if self.at_once {
            panic!("sink");
        }
        Box::pin(async { panic!("sink") })
    }
}

impl Sink<FormattedEntry> for PanicsInFlushAndClose {
    fn offer(&self, _: FormattedEntry) -> Offer {
        Offer::Accepted
    }
    fn flush(&self) -> BoxFuture<'_, ()> {
        self.fail()
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        self.fail()
    }
}

/// Sets a flag only after several polls, so a caller that stops waiting on it
/// early leaves the flag unset.
#[derive(Clone, Default)]
struct Slow {
    flushed: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
}

fn set_after_polls(flag: &AtomicBool) -> BoxFuture<'_, ()> {
    let mut left = 3;
    Box::pin(futures::future::poll_fn(move |cx| {
        if left > 0 {
            left -= 1;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        flag.store(true, Ordering::SeqCst);
        Poll::Ready(())
    }))
}

impl Sink<FormattedEntry> for Slow {
    fn offer(&self, _: FormattedEntry) -> Offer {
        Offer::Accepted
    }
    fn flush(&self) -> BoxFuture<'_, ()> {
        set_after_polls(&self.flushed)
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        set_after_polls(&self.closed)
    }
}

#[test]
fn a_fanout_child_that_panics_leaves_the_others_flushed_and_closed() {
    common::finishes(|| {
        for at_once in [false, true] {
            let survivor = Slow::default();
            let fanout = Fanout::new(vec![
                Arc::new(PanicsInFlushAndClose { at_once }) as Arc<dyn Sink<FormattedEntry>>,
                Arc::new(survivor.clone()),
            ]);

            futures::executor::block_on(fanout.flush());
            assert!(survivor.flushed.load(Ordering::SeqCst));

            futures::executor::block_on(fanout.close());
            assert!(survivor.closed.load(Ordering::SeqCst));
        }
    });
}

#[test]
fn a_direct_sink_that_panics_in_flush_leaves_the_others_flushed() {
    common::finishes(|| {
        for at_once in [false, true] {
            let survivor = Slow::default();
            let logger = Logger::builder()
                .transport(LoggerTransport::from_sink(PanicsInFlushAndClose {
                    at_once,
                }))
                .transport(LoggerTransport::from_sink(survivor.clone()))
                .build();

            assert!(logger.flush().is_ok());
            assert!(survivor.flushed.load(Ordering::SeqCst));
        }
    });
}
