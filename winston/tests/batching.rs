use logform::{FormattedEntry, LogInfo};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use winston::Logger;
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
