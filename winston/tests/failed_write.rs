mod common;

use logform::{FormattedEntry, LogInfo};
use std::sync::{Arc, Mutex};
use winston::Logger;
use winston_transport::{Transport, TransportError, TransportResult};

/// Fails the writes whose 0-based index is in `fail_at`, records the rest.
#[derive(Clone)]
struct FlakyTransport {
    seen: Arc<Mutex<Vec<String>>>,
    calls: Arc<Mutex<usize>>,
    fail_at: Vec<usize>,
}

impl FlakyTransport {
    fn new(fail_at: Vec<usize>) -> Self {
        Self {
            seen: Arc::new(Mutex::new(Vec::new())),
            calls: Arc::new(Mutex::new(0)),
            fail_at,
        }
    }

    fn delivered(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

impl Transport for FlakyTransport {
    const MEDIUM: winston_transport::Medium = winston_transport::Medium::Local;

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        let idx = {
            let mut calls = self.calls.lock().unwrap();
            let idx = *calls;
            *calls += 1;
            idx
        };
        if self.fail_at.contains(&idx) {
            return Err(TransportError::other(std::io::Error::other(
                "transient failure",
            )));
        }
        self.seen.lock().unwrap().push(entry.info.message);
        Ok(())
    }
}

/// A recoverable write error must not end the transport. Every entry after the
/// failed one is still delivered.
#[test]
fn transport_keeps_receiving_after_a_failed_write() {
    let flaky = FlakyTransport::new(vec![0]);
    let logger = Logger::builder().transport(flaky.clone()).build();

    for i in 0..5 {
        logger.log(LogInfo::new("info", format!("entry-{i}")));
    }
    logger.flush().unwrap();

    assert_eq!(
        flaky.delivered(),
        vec!["entry-1", "entry-2", "entry-3", "entry-4"],
        "entries after a single failed write were lost"
    );
}

/// The failing transport must not affect a sibling.
#[test]
fn failed_write_does_not_affect_sibling_transport() {
    let flaky = FlakyTransport::new(vec![0]);
    let healthy = common::MockTransport::new();
    let logger = Logger::builder()
        .transport(flaky)
        .transport(healthy.clone())
        .build();

    for i in 0..5 {
        logger.log(LogInfo::new("info", format!("entry-{i}")));
    }
    logger.flush().unwrap();

    assert_eq!(healthy.log_count(), 5);
}
