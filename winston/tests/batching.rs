use logform::{FormattedEntry, LogInfo};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use winston::{Logger, LoggerTransport, TransportOp};
use winston_transport::{Medium, Transport, TransportResult};

/// Holds its first write until released, so later entries pile up in the queue.
struct Gated {
    gate: Mutex<mpsc::Receiver<()>>,
    first: bool,
    batches: Arc<Mutex<Vec<usize>>>,
    singles: Arc<Mutex<usize>>,
}

impl Transport for Gated {
    const MEDIUM: Medium = Medium::Local;
    const BATCHED: bool = true;

    async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
        if self.first {
            self.first = false;
            self.gate.lock().unwrap().recv().unwrap();
        }
        *self.singles.lock().unwrap() += 1;
        Ok(())
    }

    async fn log_batch(&mut self, entries: Vec<FormattedEntry>) -> TransportResult<()> {
        self.batches.lock().unwrap().push(entries.len());
        Ok(())
    }
}

#[test]
fn entries_queued_behind_a_slow_write_arrive_as_one_batch() {
    let (release, gate) = mpsc::channel();
    let batches = Arc::new(Mutex::new(Vec::new()));
    let singles = Arc::new(Mutex::new(0));
    let logger = Logger::builder()
        .transport(Gated {
            gate: Mutex::new(gate),
            first: true,
            batches: Arc::clone(&batches),
            singles: Arc::clone(&singles),
        })
        .build();

    logger.log(LogInfo::new("info", "first"));
    for i in 0..10 {
        logger.log(LogInfo::new("info", format!("queued-{i}")));
    }
    release.send(()).unwrap();
    logger.flush().unwrap();

    let total: usize = batches.lock().unwrap().iter().sum::<usize>() + *singles.lock().unwrap();
    assert_eq!(total, 11, "every entry is delivered exactly once");
    assert!(
        batches.lock().unwrap().iter().any(|&n| n > 1),
        "queued entries were not batched: {:?}",
        batches.lock().unwrap()
    );
}

#[test]
fn a_flush_barrier_orders_after_the_batch() {
    let (release, gate) = mpsc::channel();
    let batches = Arc::new(Mutex::new(Vec::new()));
    let singles = Arc::new(Mutex::new(0));
    let logger = Logger::builder()
        .transport(Gated {
            gate: Mutex::new(gate),
            first: true,
            batches: Arc::clone(&batches),
            singles: Arc::clone(&singles),
        })
        .build();

    for i in 0..5 {
        logger.log(LogInfo::new("info", format!("e{i}")));
    }
    release.send(()).unwrap();
    logger.flush().unwrap();

    let delivered: usize = batches.lock().unwrap().iter().sum::<usize>() + *singles.lock().unwrap();
    assert_eq!(delivered, 5, "flush returned before the batch was written");
}

/// Rejects every write, holding the first until released.
struct Rejecting {
    gate: Mutex<mpsc::Receiver<()>>,
    calls: Arc<Mutex<Vec<usize>>>,
}

impl Rejecting {
    fn reject(&self, entries: usize) -> TransportResult<()> {
        self.calls.lock().unwrap().push(entries);
        Err(std::io::Error::other("rejected").into())
    }
}

impl Transport for Rejecting {
    const MEDIUM: Medium = Medium::Local;
    const BATCHED: bool = true;

    async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
        let _ = self.gate.lock().unwrap().recv();
        self.reject(1)
    }

    async fn log_batch(&mut self, entries: Vec<FormattedEntry>) -> TransportResult<()> {
        let _ = self.gate.lock().unwrap().recv();
        self.reject(entries.len())
    }

    async fn flush(&mut self) -> TransportResult<()> {
        Err(std::io::Error::other("flush failed").into())
    }
}

#[test]
fn a_failed_batch_counts_every_entry_and_reports_once() {
    let (release, gate) = mpsc::channel();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let reports = Arc::new(Mutex::new(Vec::new()));
    let logger = Logger::builder().build();
    let handle = logger
        .add_transport(
            LoggerTransport::new(Rejecting {
                gate: Mutex::new(gate),
                calls: Arc::clone(&calls),
            })
            .on_error({
                let reports = Arc::clone(&reports);
                move |op, _| reports.lock().unwrap().push(op)
            }),
        )
        .unwrap();

    for i in 0..10 {
        logger.log(LogInfo::new("info", format!("e{i}")));
    }
    drop(release);
    logger.flush().unwrap();

    let calls = calls.lock().unwrap().clone();
    assert!(
        calls.iter().any(|&n| n > 1),
        "nothing was batched: {calls:?}"
    );
    let mut expected = vec![TransportOp::Log; calls.len()];
    expected.push(TransportOp::Flush);
    assert_eq!(*reports.lock().unwrap(), expected);
    // Ten entries, and one for the failed flush.
    assert_eq!(logger.transport_stats(handle).unwrap().failed_total, 11);
}
