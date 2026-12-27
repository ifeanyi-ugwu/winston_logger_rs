//! The sink contract and its combinators.
//!
//! A [`Sink`] accepts one entry at a time without waiting for room and reports
//! what it did with it as an [`Offer`]. Queues, formatters, fan-out and direct
//! writers are all sinks or wrap one, so any of them composes with any other.

use std::io;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::FutureExt;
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

/// The outcome of a pending offer once waited on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    /// The sink took the entry.
    Accepted,
    /// The sink discarded the entry.
    Dropped,
    /// The sink closed before it took the entry.
    Closed,
}

/// A full sink's claim on the next free slot, holding the entry until then.
///
/// An implementation that discards the entry on a thread that
/// [is delivering](crate::is_delivering) returns [`Settled::Dropped`].
pub trait Pending: Send {
    /// Park the calling thread until the sink takes the entry or closes. While
    /// [`is_delivering`](crate::is_delivering) is `true` the thread can be the
    /// one that makes room, so an implementation drops the entry instead.
    fn block(self: Box<Self>) -> Settled;

    /// Yield the task until the sink takes the entry or closes. Dropping the
    /// future abandons the entry.
    #[cfg(feature = "async-log")]
    fn wait(self: Box<Self>) -> BoxFuture<'static, Settled>;
}

/// Offers each entry to every child sink.
///
/// `offer` makes one pass over all children without waiting for room, so a full
/// child does not hold up the offers to the others. Children that returned
/// [`Offer::Pending`] are waited on afterwards: [`Offer::block`] takes them one
/// at a time in order, and `Offer::wait` takes them together. `offer` returns
/// [`Offer::Pending`] if any child did, [`Offer::Closed`] if every child is
/// closed, and [`Offer::Accepted`] otherwise, even when a child filtered or
/// dropped the entry. A waited offer settles as [`Settled::Closed`] if every
/// child was closed, and [`Settled::Accepted`] otherwise.
///
/// A child that panics in `flush` or `close` does not stop the others from
/// finishing theirs, and the panic does not reach the caller.
pub struct Fanout<E> {
    sinks: Vec<Arc<dyn Sink<E>>>,
}

impl<E> Fanout<E> {
    /// Children are offered each entry in the order given. Every child but the last
    /// receives a clone. The set is fixed once built, and an empty one accepts and
    /// discards every entry.
    pub fn new(sinks: Vec<Arc<dyn Sink<E>>>) -> Self {
        Self { sinks }
    }

    /// The number of child sinks, closed ones included. It does not count entries.
    pub fn len(&self) -> usize {
        self.sinks.len()
    }

    /// Whether there are no child sinks, so that offered entries go nowhere.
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
        // Whether a child that is not pending still takes entries. An empty
        // fanout has no closed child to report.
        let mut open = self.sinks.is_empty();
        let last = self.sinks.len().saturating_sub(1);
        for (i, sink) in self.sinks.iter().enumerate() {
            let e = if i == last {
                entry.take().expect("entry consumed before the last sink")
            } else {
                entry.as_ref().expect("entry consumed early").clone()
            };
            match sink.offer(e) {
                Offer::Pending(p) => pending.push(p),
                Offer::Closed => {}
                _ => open = true,
            }
        }
        if !pending.is_empty() {
            Offer::Pending(Box::new(PendingAll { pending, open }))
        } else if open {
            Offer::Accepted
        } else {
            Offer::Closed
        }
    }

    fn flush(&self) -> BoxFuture<'_, ()> {
        Box::pin(for_each_child(&self.sinks, |s| s.flush()))
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(for_each_child(&self.sinks, |s| s.close()))
    }
}

/// Runs `run` on every child. A panic ends that child's part only: the others
/// still have to finish.
async fn for_each_child<'a, E>(
    sinks: &'a [Arc<dyn Sink<E>>],
    run: impl Fn(&'a dyn Sink<E>) -> BoxFuture<'a, ()>,
) {
    let run = &run;
    // `run` is called inside the async block so that a panic in the method
    // itself is caught, as well as one in the future it returns.
    let parts = sinks
        .iter()
        .map(|sink| AssertUnwindSafe(async move { run(&**sink).await }).catch_unwind());
    futures::future::join_all(parts).await;
}

/// The pending children of one [`Fanout`] offer.
struct PendingAll {
    pending: Vec<Box<dyn Pending>>,
    /// A child that was not pending still takes entries.
    open: bool,
}

/// [`Settled::Closed`] only if every child of the fanout was closed.
fn settle_all(open: bool, settled: impl IntoIterator<Item = Settled>) -> Settled {
    // Counted first so that every child is waited on.
    let accepting = settled
        .into_iter()
        .filter(|&s| s != Settled::Closed)
        .count();
    if open || accepting > 0 {
        Settled::Accepted
    } else {
        Settled::Closed
    }
}

impl Pending for PendingAll {
    fn block(self: Box<Self>) -> Settled {
        settle_all(self.open, self.pending.into_iter().map(|p| p.block()))
    }

    #[cfg(feature = "async-log")]
    fn wait(self: Box<Self>) -> BoxFuture<'static, Settled> {
        Box::pin(async move {
            let waits = self.pending.into_iter().map(|p| p.wait());
            settle_all(self.open, futures::future::join_all(waits).await)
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
    /// Use it to format entries when composing sinks without a
    /// [`Logger`](crate::Logger), which applies formats itself.
    ///
    /// `format` runs both its transforms and its finalizer on every offer, on the
    /// offering thread. With `None`, a text sink such as [`WriteSink`] writes
    /// `info message {"key":1}`, the metadata alone being JSON. Several sinks can share one
    /// pipeline through the `Arc`, but each `Formatted` renders separately. To render
    /// once for several destinations, wrap a [`Fanout`] in one `Formatted`.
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
///
/// `close` flushes and drops the writer. Called from inside a writer that holds
/// or blocks this one, it refuses later entries but leaves the writer to be
/// dropped with the sink.
///
/// Loggers that share one sink through an [`Arc`] share its `close`: closing,
/// removing or dropping it in one of them closes the writer for all. Entries the
/// others log afterwards are lost, and neither their stats nor `failed_total`
/// count them.
pub struct WriteSink<W> {
    /// `None` once `close` has released it.
    writer: Mutex<Option<W>>,
    closed: AtomicBool,
    failed: AtomicU64,
}

impl<W: io::Write + Send> WriteSink<W> {
    /// The sink owns `writer` and guards it with a mutex, so the writer does not need
    /// `Sync`. Use it as a [`Sink`], or attach it to a
    /// [`Logger`](crate::Logger) with
    /// [`LoggerTransport::from_sink`](crate::LoggerTransport::from_sink).
    pub fn new(writer: W) -> Self {
        Self {
            writer: Mutex::new(Some(writer)),
            closed: AtomicBool::new(false),
            failed: AtomicU64::new(0),
        }
    }

    /// Writes and flushes that returned an error or were refused because they
    /// came from inside a writer.
    pub fn failed_total(&self) -> u64 {
        self.failed.load(Ordering::Relaxed)
    }

    /// Runs `write` under the lock and counts it unless it succeeds.
    fn with_writer<R>(&self, write: impl FnOnce(&mut Option<W>) -> io::Result<R>) -> Result<R, ()> {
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
        // Before the lock, so that a closed sink is not reported as `Dropped`
        // when the lock is refused.
        if self.closed.load(Ordering::Relaxed) {
            return Offer::Closed;
        }
        let written = self.with_writer(|writer| match writer {
            // `close` can start while this waits for the lock.
            Some(writer) if !self.closed.load(Ordering::Relaxed) => {
                writeln!(writer, "{entry}").map(|()| Offer::Accepted)
            }
            _ => Ok(Offer::Closed),
        });
        written.unwrap_or(Offer::Dropped)
    }

    fn flush(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            // Counted by `with_writer`.
            let _ = self.with_writer(|writer| writer.as_mut().map_or(Ok(()), W::flush));
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.closed.store(true, Ordering::Relaxed);
            let mut released = None;
            // Counted by `with_writer`. A failed flush still releases the writer.
            let _ = self.with_writer(|writer| {
                let flushed = writer.as_mut().map_or(Ok(()), W::flush);
                released = writer.take();
                flushed
            });
            // Dropped outside the lock: the writer's `Drop` can log into this
            // sink.
            let _mark = Mark::writer();
            drop(released);
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;
    use std::sync::{OnceLock, Weak};

    /// Records offers; `Full` makes every offer pending.
    struct Recorder {
        seen: StdMutex<Vec<u32>>,
        full: bool,
    }

    struct PendingRecord(Arc<Recorder>, u32);
    impl Pending for PendingRecord {
        fn block(self: Box<Self>) -> Settled {
            self.0.seen.lock().unwrap().push(self.1);
            Settled::Accepted
        }
        #[cfg(feature = "async-log")]
        fn wait(self: Box<Self>) -> BoxFuture<'static, Settled> {
            Box::pin(async move { self.block() })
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

    struct ClosedSink;
    impl Sink<u32> for ClosedSink {
        fn offer(&self, _: u32) -> Offer {
            Offer::Closed
        }
        fn flush(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
        fn close(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    #[test]
    fn fanout_is_closed_only_when_every_child_is() {
        let closed = || Arc::new(ClosedSink) as Arc<dyn Sink<u32>>;
        let (open, open_sink) = recorder(false);

        let all = Fanout::new(vec![closed(), closed()]).offer(1);
        let some = Fanout::new(vec![closed(), open_sink]).offer(2);
        let none = Fanout::<u32>::new(Vec::new()).offer(3);

        assert!(matches!(all, Offer::Closed));
        assert!(matches!(some, Offer::Accepted));
        assert_eq!(*open.seen.lock().unwrap(), vec![2]);
        assert!(matches!(none, Offer::Accepted));
    }

    #[test]
    fn a_waited_fanout_is_closed_only_when_every_child_is() {
        struct Settles(Settled);
        impl Pending for Settles {
            fn block(self: Box<Self>) -> Settled {
                self.0
            }
            #[cfg(feature = "async-log")]
            fn wait(self: Box<Self>) -> BoxFuture<'static, Settled> {
                Box::pin(async move { self.0 })
            }
        }
        struct Child(Option<Settled>);
        impl Sink<u32> for Child {
            fn offer(&self, _: u32) -> Offer {
                match self.0 {
                    Some(settled) => Offer::Pending(Box::new(Settles(settled))),
                    None => Offer::Closed,
                }
            }
            fn flush(&self) -> BoxFuture<'_, ()> {
                Box::pin(async {})
            }
            fn close(&self) -> BoxFuture<'_, ()> {
                Box::pin(async {})
            }
        }
        let settle = |children: [Option<Settled>; 2]| {
            let children = children.map(|c| Arc::new(Child(c)) as Arc<dyn Sink<u32>>);
            match Fanout::new(children.into()).offer(1) {
                Offer::Pending(pending) => pending.block(),
                _ => panic!("no child was pending"),
            }
        };

        let closed = Some(Settled::Closed);
        assert_eq!(settle([closed, closed]), Settled::Closed);
        assert_eq!(settle([closed, None]), Settled::Closed);
        assert_eq!(settle([closed, Some(Settled::Accepted)]), Settled::Accepted);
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

    fn line(message: &str) -> FormattedEntry {
        FormattedEntry::new(LogInfo::new("info", message), None)
    }

    #[test]
    fn write_sink_refuses_entries_after_close() {
        let out = Shared::default();
        let sink = WriteSink::new(out.clone());
        assert!(matches!(sink.offer(line("before")), Offer::Accepted));

        futures::executor::block_on(sink.close());

        assert!(matches!(sink.offer(line("after")), Offer::Closed));
        let written = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
        assert_eq!(written.lines().count(), 1, "{written:?}");
        assert!(written.contains("before"), "{written:?}");
        assert_eq!(sink.failed_total(), 0);
    }

    #[test]
    fn write_sink_close_releases_the_writer() {
        struct Released(Arc<AtomicBool>);
        impl io::Write for Released {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        impl Drop for Released {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let released = Arc::new(AtomicBool::new(false));
        let sink = WriteSink::new(Released(Arc::clone(&released)));

        futures::executor::block_on(sink.close());

        assert!(released.load(Ordering::Relaxed), "writer still held");
    }

    #[test]
    fn write_sink_writer_can_log_into_its_sink_while_dropping() {
        type Own = Arc<OnceLock<Weak<WriteSink<Farewell>>>>;
        struct Farewell {
            sink: Own,
            refused: Arc<AtomicBool>,
        }
        impl io::Write for Farewell {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        impl Drop for Farewell {
            fn drop(&mut self) {
                if let Some(sink) = self.sink.get().and_then(Weak::upgrade) {
                    let offer = sink.offer(line("bye"));
                    self.refused
                        .store(matches!(offer, Offer::Closed), Ordering::Relaxed);
                }
            }
        }
        crate::test_support::finishes(|| {
            let own = Own::default();
            let refused = Arc::new(AtomicBool::new(false));
            let sink = Arc::new(WriteSink::new(Farewell {
                sink: Arc::clone(&own),
                refused: Arc::clone(&refused),
            }));
            assert!(own.set(Arc::downgrade(&sink)).is_ok());

            futures::executor::block_on(sink.close());

            assert!(refused.load(Ordering::Relaxed));
        });
    }
}
