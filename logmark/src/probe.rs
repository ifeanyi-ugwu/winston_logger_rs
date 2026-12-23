//! The writer every adapter logs into.

use std::fmt;
use std::fs::File;
use std::io::{self, LineWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// Larger than any record, so a record reaches the file in one write.
const LINE_CAPACITY: usize = 8 * 1024;

#[derive(Default)]
struct Counts {
    records: AtomicU64,
    writes: AtomicU64,
}

/// Sits under the line buffer, so it sees what the OS sees.
struct Counted {
    file: File,
    counts: Arc<Counts>,
    stall: Option<Duration>,
}

impl Write for Counted {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(stall) = self.stall.take() {
            thread::sleep(stall);
        }
        let written = self.file.write(buf)?;
        let records = buf[..written].iter().filter(|&&b| b == b'\n').count();
        self.counts.writes.fetch_add(1, Ordering::Relaxed);
        self.counts
            .records
            .fetch_add(records as u64, Ordering::Release);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// A line-buffered file that counts the records and writes reaching it.
/// Clones share the file and the counts. Every logger gets the same buffering,
/// whatever it would have done with a file of its own.
#[derive(Clone)]
pub struct ProbeWriter {
    line: Arc<Mutex<LineWriter<Counted>>>,
    counts: Arc<Counts>,
}

impl ProbeWriter {
    /// `stall` delays the first write, which holds a worker still long enough
    /// for the producers to fill its queue.
    pub fn create(path: &Path, stall: Option<Duration>) -> io::Result<Self> {
        let counts = Arc::new(Counts::default());
        let counted = Counted {
            file: File::create(path)?,
            counts: Arc::clone(&counts),
            stall,
        };
        Ok(Self {
            line: Arc::new(Mutex::new(LineWriter::with_capacity(
                LINE_CAPACITY,
                counted,
            ))),
            counts,
        })
    }

    pub fn records(&self) -> u64 {
        self.counts.records.load(Ordering::Acquire)
    }

    pub fn writes(&self) -> u64 {
        self.counts.writes.load(Ordering::Relaxed)
    }

    /// Waits until `records` have reached the file. False on timeout.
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
