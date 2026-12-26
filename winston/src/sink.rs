//! The sink contract and its combinators.
//!
//! A [`Sink`] accepts one entry at a time without waiting for room and reports
//! what it did with it as an [`Offer`]. Queues, formatters, fan-out and direct
//! writers are all sinks or wrap one, so any of them composes with any other.

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use futures::future::BoxFuture;
use logform::{FormatPipeline, FormattedEntry, LogInfo};
use parking_lot::Mutex;

use crate::delivery::{in_writer, Mark};

/// A destination for entries of type `E`.
pub trait Sink<E>: Send + Sync {
    /// Offer one entry without waiting for room: a full sink whose policy is to
    /// wait returns [`Offer::Pending`], and the caller decides how to wait. A
    /// direct sink such as [`WriteSink`] writes on the caller's thread before
    /// returning, so the call can block on that write.
    fn offer(&self, entry: E) -> Offer;

    /// Resolves once the sink has attempted to write every entry it accepted
    /// earlier and to flush the underlying destination. A failure is not
    /// returned.
    fn flush(&self) -> BoxFuture<'_, ()>;

    /// Flush, then release the destination. Entries offered afterwards return
    /// [`Offer::Closed`].
    fn close(&self) -> BoxFuture<'_, ()>;
}

impl<E, S: Sink<E> + ?Sized> Sink<E> for Arc<S> {
    fn offer(&self, entry: E) -> Offer {
        (**self).offer(entry)
    }
    fn flush(&self) -> BoxFuture<'_, ()> {
        (**self).flush()
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        (**self).close()
    }
}

/// What a sink did with an offered entry.
#[must_use = "an Offer::Pending entry is not delivered until it is blocked on or awaited"]
pub enum Offer {
    /// The sink took the entry.
    Accepted,
    /// A level or format stage rejected the entry. This is not an error.
    Filtered,
    /// The sink discarded the entry: it was full under a drop policy, or a
    /// direct write failed or was refused.
    Dropped,
    /// The sink is closed.
    Closed,
    /// The sink is full and its policy is to wait. Resolve with
    /// [`Offer::block`] or, under the `async-log` feature, `Offer::wait`.
    Pending(Box<dyn Pending>),
}

impl Offer {
    /// Park the calling thread until the sink takes a pending entry or closes.
    /// An entry still waiting when the sink closes is discarded. No-op for every
    /// other outcome. See [`Pending::block`] for when it does not park.
    pub fn block(self) {
        if let Offer::Pending(p) = self {
            p.block();
        }
    }

    /// Yield the task until the sink takes a pending entry or closes. An entry
    /// still waiting when the sink closes is discarded. No-op for every other
    /// outcome. Dropping the future abandons the entry.
    #[cfg(feature = "async-log")]
    pub async fn wait(self) {
        if let Offer::Pending(p) = self {
            p.wait().await;
        }
    }
}

/// A full sink's claim on the next free slot, holding the entry until then.
pub trait Pending: Send {
    /// Park the calling thread until the sink takes the entry or closes. While
    /// [`is_delivering`](crate::is_delivering) is `true` the thread can be the
    /// one that makes room, so an implementation drops the entry instead.
    fn block(self: Box<Self>);

    /// Yield the task until the sink takes the entry or closes. Dropping the
    /// future abandons the entry.
    #[cfg(feature = "async-log")]
    fn wait(self: Box<Self>) -> BoxFuture<'static, ()>;
}

/// Offers each entry to every child sink.
///
/// `offer` makes one pass over all children without waiting for room, so a full
/// child does not hold up the offers to the others. Children that returned
/// [`Offer::Pending`] are waited on afterwards: [`Offer::block`] takes them one
/// at a time in order, and `Offer::wait` takes them together. `offer` returns
/// [`Offer::Pending`] if any child did and [`Offer::Accepted`] otherwise, even
/// when a child filtered or dropped the entry.
pub struct Fanout<E> {
    sinks: Vec<Arc<dyn Sink<E>>>,
}

impl<E> Fanout<E> {
    pub fn new(sinks: Vec<Arc<dyn Sink<E>>>) -> Self {
        Self { sinks }
    }

    pub fn len(&self) -> usize {
        self.sinks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sinks.is_empty()
    }
}

impl<E> Sink<E> for Fanout<E>
where
    E: Clone + Send + 'static,
{
    fn offer(&self, entry: E) -> Offer {
        let mut pending: Vec<Box<dyn Pending>> = Vec::new();
        let mut entry = Some(entry);
        let last = self.sinks.len().saturating_sub(1);
        for (i, sink) in self.sinks.iter().enumerate() {
            let e = if i == last {
                entry.take().expect("entry consumed before the last sink")
            } else {
                entry.as_ref().expect("entry consumed early").clone()
            };
            if let Offer::Pending(p) = sink.offer(e) {
                pending.push(p);
            }
        }
        if pending.is_empty() {
            Offer::Accepted
        } else {
            Offer::Pending(Box::new(PendingAll(pending)))
        }
    }

    fn flush(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            futures::future::join_all(self.sinks.iter().map(|s| s.flush())).await;
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            futures::future::join_all(self.sinks.iter().map(|s| s.close())).await;
        })
    }
}

struct PendingAll(Vec<Box<dyn Pending>>);

impl Pending for PendingAll {
    fn block(self: Box<Self>) {
        for p in self.0 {
            p.block();
        }
    }

    #[cfg(feature = "async-log")]
    fn wait(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            futures::future::join_all(self.0.into_iter().map(|p| p.wait())).await;
        })
    }
}

/// Applies a [`FormatPipeline`] to each [`LogInfo`] and passes the result to
/// the inner sink. An entry the pipeline drops is [`Offer::Filtered`]. With no
/// pipeline the entry passes through unrendered.
pub struct Formatted<S> {
    format: Option<Arc<FormatPipeline>>,
    inner: S,
}

impl<S> Formatted<S> {
    pub fn new(format: Option<Arc<FormatPipeline>>, inner: S) -> Self {
        Self { format, inner }
    }
}

impl<S: Sink<FormattedEntry>> Sink<LogInfo> for Formatted<S> {
    fn offer(&self, info: LogInfo) -> Offer {
        let entry = match &self.format {
            Some(format) => match format.apply(info) {
                Some(entry) => entry,
                None => return Offer::Filtered,
            },
            None => FormattedEntry::new(info, None),
        };
        self.inner.offer(entry)
    }

    fn flush(&self) -> BoxFuture<'_, ()> {
        self.inner.flush()
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        self.inner.close()
    }
}

/// Writes each entry as a line to `W` on the caller's thread. There is no
/// queue and no worker, so the line is handed to `W` before `offer` returns.
/// With an unbuffered writer such as [`File`](std::fs::File) the line survives a
/// crash of the process that follows. `offer` does not flush, so a
/// [`BufWriter`](std::io::BufWriter) can still hold the line and lose it. The
/// caller pays for the write.
///
/// An entry or a flush that arrives from inside this sink's own writer, as when
/// the writer emits a `tracing` event, is dropped and counted. The same applies
/// to a second `WriteSink` that another thread is writing to at that moment,
/// because the two threads could be waiting for each other.
pub struct WriteSink<W> {
    writer: Mutex<W>,
    failed: AtomicU64,
}

impl<W: io::Write + Send> WriteSink<W> {
    pub fn new(writer: W) -> Self {
        Self {
            writer: Mutex::new(writer),
            failed: AtomicU64::new(0),
        }
    }

    /// Writes and flushes that returned an error or were refused because they
    /// came from inside a writer.
    pub fn failed_total(&self) -> u64 {
        self.failed.load(Ordering::Relaxed)
    }

    /// Runs `write` under the lock and counts it unless it succeeds.
    fn with_writer(&self, write: impl FnOnce(&mut W) -> io::Result<()>) -> Result<(), ()> {
        // A thread already inside a writer never waits for a lock: it can hold
        // this one, or one that this lock's owner is waiting for.
        let writer = if in_writer() {
            self.writer.try_lock()
        } else {
            Some(self.writer.lock())
        };
        let written = writer.and_then(|mut writer| {
            let _mark = Mark::writer();
            write(&mut writer).ok()
        });
        written.ok_or_else(|| {
            self.failed.fetch_add(1, Ordering::Relaxed);
        })
    }
}

impl<W: io::Write + Send> Sink<FormattedEntry> for WriteSink<W> {
    fn offer(&self, entry: FormattedEntry) -> Offer {
        match self.with_writer(|writer| writeln!(writer, "{entry}")) {
            Ok(()) => Offer::Accepted,
            Err(()) => Offer::Dropped,
        }
    }

    fn flush(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            // Counted by `with_writer`.
            let _ = self.with_writer(|writer| writer.flush());
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        self.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    /// Records offers; `Full` makes every offer pending.
    struct Recorder {
        seen: StdMutex<Vec<u32>>,
        full: bool,
    }

    struct PendingRecord(Arc<Recorder>, u32);
    impl Pending for PendingRecord {
        fn block(self: Box<Self>) {
            self.0.seen.lock().unwrap().push(self.1);
        }
        #[cfg(feature = "async-log")]
        fn wait(self: Box<Self>) -> BoxFuture<'static, ()> {
            Box::pin(async move { self.0.seen.lock().unwrap().push(self.1) })
        }
    }

    struct RecorderSink(Arc<Recorder>);
    impl Sink<u32> for RecorderSink {
        fn offer(&self, entry: u32) -> Offer {
            if self.0.full {
                Offer::Pending(Box::new(PendingRecord(Arc::clone(&self.0), entry)))
            } else {
                self.0.seen.lock().unwrap().push(entry);
                Offer::Accepted
            }
        }
        fn flush(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
        fn close(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    fn recorder(full: bool) -> (Arc<Recorder>, Arc<dyn Sink<u32>>) {
        let r = Arc::new(Recorder {
            seen: StdMutex::new(Vec::new()),
            full,
        });
        (Arc::clone(&r), Arc::new(RecorderSink(r)))
    }

    #[test]
    fn fanout_delivers_to_every_child_without_waiting_on_a_full_one() {
        let (open, open_sink) = recorder(false);
        let (full, full_sink) = recorder(true);
        let fanout = Fanout::new(vec![full_sink, open_sink]);

        let offer = fanout.offer(7);

        assert_eq!(
            *open.seen.lock().unwrap(),
            vec![7],
            "open child waited behind the full one"
        );
        assert!(full.seen.lock().unwrap().is_empty());
        assert!(matches!(offer, Offer::Pending(_)));
        offer.block();
        assert_eq!(*full.seen.lock().unwrap(), vec![7]);
    }

    #[test]
    fn fanout_with_no_pending_child_is_accepted() {
        let (_, a) = recorder(false);
        let (_, b) = recorder(false);
        assert!(matches!(Fanout::new(vec![a, b]).offer(1), Offer::Accepted));
    }

    #[test]
    fn formatted_reports_a_dropped_entry_as_filtered() {
        struct Drop_;
        impl logform::Format<LogInfo> for Drop_ {
            type Out = LogInfo;
            fn transform(&self, _: LogInfo) -> Option<LogInfo> {
                None
            }
        }
        use logform::FinalizeExt;
        let sink = Formatted::new(
            Some(Arc::new(Drop_.into_pipeline())),
            WriteSink::new(Vec::<u8>::new()),
        );
        assert!(matches!(
            sink.offer(LogInfo::new("info", "x")),
            Offer::Filtered
        ));
    }

    /// `Vec<u8>` behind a shared handle, so the test can read what was written.
    #[derive(Clone, Default)]
    struct Shared(Arc<StdMutex<Vec<u8>>>);
    impl io::Write for Shared {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn write_sink_writes_before_offer_returns() {
        let out = Shared::default();
        let sink = Formatted::new(None, WriteSink::new(out.clone()));

        assert!(matches!(
            sink.offer(LogInfo::new("info", "hello")),
            Offer::Accepted
        ));

        let written = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
        assert!(
            written.contains("hello"),
            "line not written synchronously: {written:?}"
        );
        assert!(written.ends_with('\n'));
    }

    #[test]
    fn write_sink_counts_a_failed_write_and_drops() {
        struct Broken;
        impl io::Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::other("closed"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let sink = WriteSink::new(Broken);
        assert!(matches!(
            sink.offer(FormattedEntry::new(LogInfo::new("info", "x"), None)),
            Offer::Dropped
        ));
        assert_eq!(sink.failed_total(), 1);
    }
}
