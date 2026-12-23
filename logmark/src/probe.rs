//! The writer every adapter logs into.

use std::fmt;
use std::fs::File;
use std::hint::black_box;
use std::io::{self, LineWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// Larger than any record, so a record reaches the file in one write.
const LINE_CAPACITY: usize = 8 * 1024;

#[derive(Default)]
struct Counts {
    records: AtomicU64,
    writes: AtomicU64,
    bytes: AtomicU64,
    /// The record whose arrival is timed. Zero times nothing.
    target: AtomicU64,
    reached: OnceLock<Instant>,
}

enum Sink {
    File(File),
    /// Takes the bytes and keeps none.
    Null,
}

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Sink::File(file) => file.write(buf),
            Sink::Null => Ok(black_box(buf).len()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Sink::File(file) => file.flush(),
            Sink::Null => Ok(()),
        }
    }
}

/// Sits under the line buffer, so it sees what the OS sees.
struct Counted {
    sink: Sink,
    counts: Arc<Counts>,
    stall: Option<Duration>,
}

impl Write for Counted {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(stall) = self.stall.take() {
            thread::sleep(stall);
        }
        let written = self.sink.write(buf)?;
        let records = buf[..written].iter().filter(|&&b| b == b'\n').count();
        self.counts.writes.fetch_add(1, Ordering::Relaxed);
        self.counts
            .bytes
            .fetch_add(written as u64, Ordering::Relaxed);
        let before = self
            .counts
            .records
            .fetch_add(records as u64, Ordering::Release);
        let target = self.counts.target.load(Ordering::Relaxed);
        if before < target && before + records as u64 >= target {
            // Only the write that crosses the target gets here.
            let _ = self.counts.reached.set(Instant::now());
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.sink.flush()
    }
}

/// A line-buffered file or null device that counts the records and writes reaching it.
/// Clones share the output and the counts. Every logger gets the same buffering,
/// whatever it would have done with a file of its own.
#[derive(Clone)]
pub struct ProbeWriter {
    line: Arc<Mutex<LineWriter<Counted>>>,
    counts: Arc<Counts>,
}

impl ProbeWriter {
    /// `stall` delays the first write, which holds a worker still long enough
    /// for the producers to fill its queue.
    pub fn file(path: &Path, stall: Option<Duration>) -> io::Result<Self> {
        Ok(Self::new(Sink::File(File::create(path)?), stall))
    }

    pub fn null() -> Self {
        Self::new(Sink::Null, None)
    }

    fn new(sink: Sink, stall: Option<Duration>) -> Self {
        let counts = Arc::new(Counts::default());
        let counted = Counted {
            sink,
            counts: Arc::clone(&counts),
            stall,
        };
        Self {
            line: Arc::new(Mutex::new(LineWriter::with_capacity(
                LINE_CAPACITY,
                counted,
            ))),
            counts,
        }
    }

    /// Records the instant `record` records have been written. Call before
    /// they are logged.
    pub fn time_arrival_of(&self, record: u64) {
        self.counts.target.store(record, Ordering::Relaxed);
    }

    pub fn arrived(&self) -> Option<Instant> {
        self.counts.reached.get().copied()
    }

    pub fn bytes(&self) -> u64 {
        self.counts.bytes.load(Ordering::Relaxed)
    }

    pub fn records(&self) -> u64 {
        self.counts.records.load(Ordering::Acquire)
    }

    pub fn writes(&self) -> u64 {
        self.counts.writes.load(Ordering::Relaxed)
    }

    /// Waits until `records` have been written. False on timeout.
    pub fn wait_for(&self, records: u64, timeout: Duration) -> bool {
        let start = Instant::now();
        while self.records() < records {
            if start.elapsed() > timeout {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
        true
    }

    fn lock(&self) -> MutexGuard<'_, LineWriter<Counted>> {
        self.line
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Write for ProbeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.lock().write(buf)
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.lock().write_all(buf)
    }

    // The default splits one record into several `write_all` calls, each
    // taking the lock, and concurrent records could interleave.
    fn write_fmt(&mut self, args: fmt::Arguments<'_>) -> io::Result<()> {
        self.lock().write_fmt(args)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.lock().flush()
    }
}
