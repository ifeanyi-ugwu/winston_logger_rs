//! Waiting for a close while other calls still use the logger.

mod common;

use common::finishes;
use futures::executor::block_on;
use logform::{FormattedEntry, LogInfo};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, OnceLock};
use winston::Logger;
use winston_transport::{Medium, Transport, TransportResult};

type Action = Box<dyn FnOnce() + Send>;

/// Runs `on_log` before it writes its first entry.
#[derive(Default)]
struct Acting {
    on_log: Option<Action>,
    written: Arc<AtomicUsize>,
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
