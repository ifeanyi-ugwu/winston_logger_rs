//! A bounded queue feeding one worker task that owns a transport.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use futures::channel::oneshot;
use futures::future::BoxFuture;
use futures::StreamExt;
use logform::FormattedEntry;
use parking_lot::Mutex;
use winston_transport::{Transport, TransportEntry};

use crate::{
    completion::{self, Completion, Reporter},
    delivery::{is_delivering, MarkedWorker},
    logger::TransportHandle,
    logger_options::OverflowPolicy,
    mailbox::{self, ForcePush, MailboxReceiver, MailboxSender, TryPushError},
    pipeline::{
        emit_event, BackpressureEvent, EventSenders, SpawnFn, TransportOp, TransportStats,
        TransportStatsInner,
    },
    sink::{Offer, Pending, Settled, Sink},
};

/// Starts a transport's worker. Captures the typed transport and erases its
/// type behind a boxed future, so queues of different transports share one type.
pub(crate) type TransportWorkerBuilder = Box<
    dyn FnOnce(
            MailboxReceiver<SlotMessage>,
            Reporter,
            Arc<TransportStatsInner>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>>
        + Send,
>;

/// Default per-transport mailbox capacity — the buffer that bears the queue's
/// [`OverflowPolicy`]. Used when the transport doesn't override it via
/// `LoggerTransport::with_queue_capacity`.
pub const DEFAULT_TRANSPORT_QUEUE_CAPACITY: usize = 1024;

pub(crate) fn make_worker_builder<E, T>(transport: T) -> TransportWorkerBuilder
where
    E: TransportEntry,
    T: Transport<E>,
{
    Box::new(move |mailbox_rx, done, stats| {
        Box::pin(worker::<E, T>(transport, mailbox_rx, done, stats))
    })
}

/// Most entries handed to one `log_batch` call. Bounds how long a barrier waits
/// behind a batch and how much one bulk write holds.
const MAX_BATCH: usize = 64;

/// Message from the offer path to a queue's worker.
// An entry is the common message and moves through the mailbox by value; boxing
// it would allocate on every log call to shrink the rare barrier variants.
#[allow(clippy::large_enum_variant)]
pub(crate) enum SlotMessage {
    /// A fully-rendered entry.
    Entry(FormattedEntry),
    /// Barrier: the worker has written every earlier `Entry`, calls the
    /// transport's `flush`, then acks.
    Flush(oneshot::Sender<()>),
    /// The worker calls the transport's `close` and exits.
    Close,
}

impl SlotMessage {
    /// Only log entries may be evicted by `DropOldest`; barriers carry an ack
    /// or a teardown that must reach the worker.
    pub(crate) fn is_droppable(&self) -> bool {
        matches!(self, SlotMessage::Entry(_))
    }

    /// A flush whose caller stopped waiting for it.
    fn is_abandoned(&self) -> bool {
        matches!(self, SlotMessage::Flush(ack) if ack.is_canceled())
    }
}

/// The worker: owns the transport and drains the mailbox in order. It writes one
/// entry per `log` call, or for a `BATCHED` transport up to `MAX_BATCH` queued
/// entries per `log_batch` call. An error from the transport is counted and
/// reported and the worker continues, so one failed write never ends the
/// transport. `Flush` runs the transport's `flush` after every earlier entry has
/// been written. `Close` runs `close` and ends the worker; a mailbox closed
/// without `Close` is treated the same way.
async fn worker<E: TransportEntry, T: Transport<E>>(
    mut transport: T,
    mut mailbox_rx: MailboxReceiver<SlotMessage>,
    done: Reporter,
    stats: Arc<TransportStatsInner>,
) {
    // A barrier read while collecting a batch is handled after the batch.
    let mut carried = None;
    loop {
        let msg = match carried.take() {
            Some(msg) => msg,
            None => match mailbox_rx.next().await {
                Some(msg) => msg,
                None => break,
            },
        };
        match msg {
            SlotMessage::Entry(entry) => {
                let first = E::from_formatted(entry);
                let mut entries = 1;
                // A lone entry is written without allocating a batch.
                let result = if !T::BATCHED {
                    transport.log(first).await
                } else {
                    match mailbox_rx.try_next() {
                        None => transport.log(first).await,
                        Some(SlotMessage::Entry(second)) => {
                            let mut batch = vec![first, E::from_formatted(second)];
                            while batch.len() < MAX_BATCH {
                                match mailbox_rx.try_next() {
                                    Some(SlotMessage::Entry(next)) => {
                                        batch.push(E::from_formatted(next))
                                    }
                                    Some(barrier) => {
                                        carried = Some(barrier);
                                        break;
                                    }
                                    None => break,
                                }
                            }
                            entries = batch.len();
                            transport.log_batch(batch).await
                        }
                        Some(barrier) => {
                            carried = Some(barrier);
                            transport.log(first).await
                        }
                    }
                };
                if let Err(err) = result {
                    stats.record_failure(TransportOp::Log, entries, &err);
                }
            }
            SlotMessage::Flush(ack) => {
                if let Err(err) = transport.flush().await {
                    stats.record_failure(TransportOp::Flush, 1, &err);
                }
                let _ = ack.send(());
            }
            SlotMessage::Close => break,
        }
    }
    if let Err(err) = transport.close().await {
        stats.record_failure(TransportOp::Close, 1, &err);
    }
    drop(done);
}

/// A queue that ends by itself once nothing can send to it. A sender can be
/// held for as long as its owner likes, as by a suspended `log_async`, so a
/// caller that has to wait for the end does not rely on it.
#[derive(Clone)]
pub(crate) struct WatchedQueue {
    queue: Weak<QueuedInner>,
    /// Done when the worker has closed the transport or died.
    pub(crate) worker_done: Completion,
}

impl WatchedQueue {
    fn open(&self) -> Option<Queued> {
        self.queue.upgrade().map(|inner| Queued { inner })
    }

    /// Ends the queue as [`Queued::close`] does, or waits for its worker when no
    /// sender is left.
    pub(crate) async fn close(&self) {
        match self.open() {
            Some(queue) => queue.close().await,
            None => self.worker_done.wait().await,
        }
    }

    /// Waits until earlier entries are written and flushed, and for the worker
    /// to end unless someone else can still send.
    pub(crate) async fn flush(&self) {
        if let Some(queue) = self.open() {
            queue.flush().await;
        }
        if self.queue.strong_count() == 0 {
            self.worker_done.wait().await;
        }
    }
}

struct QueuedInner {
    handle: Option<TransportHandle>,
    overflow: OverflowPolicy,
    mailbox_tx: MailboxSender<SlotMessage>,
    /// Done when the worker has closed the transport or died.
    worker_done: Completion,
    stats: Arc<TransportStatsInner>,
    /// Edge-trigger state for `BackpressureEvent`. Changed only under `edge`.
    was_saturated: AtomicBool,
    /// Held across a change of `was_saturated` and the send of its event, so
    /// that events arrive in the order of the changes.
    edge: Mutex<()>,
    event_senders: Option<EventSenders>,
}

/// A sink that queues entries in a bounded mailbox and writes them on a worker
/// task that owns the transport.
///
/// A full mailbox applies the [`OverflowPolicy`]: `Block` returns
/// [`Offer::Pending`], the drop policies discard an entry. Blocking on a pending
/// offer from a thread that [is delivering](crate::is_delivering) an entry drops
/// it instead of waiting. `flush` and `close` never wait for room in the mailbox
/// and never park the thread. Their futures wait for the worker, so a transport
/// that awaits either one on its own queue never finishes. Cloning shares the
/// queue. Dropping the last clone without `close` leaves the worker to write what
/// is queued and close the transport, with nothing waiting for it.
#[derive(Clone)]
pub struct Queued {
    inner: Arc<QueuedInner>,
}

impl Queued {
    /// Spawn a worker for `transport` on `spawn`. `capacity` is clamped to at
    /// least 1.
    pub fn new<E: TransportEntry, T: Transport<E>>(
        transport: T,
        spawn: &SpawnFn,
        capacity: usize,
        overflow: OverflowPolicy,
    ) -> Self {
        Self::spawn(
            make_worker_builder::<E, T>(transport),
            spawn,
            capacity,
            overflow,
            None,
            Arc::new(TransportStatsInner::default()),
            None,
        )
    }

    pub(crate) fn spawn(
        builder: TransportWorkerBuilder,
        spawn: &SpawnFn,
        capacity: usize,
        overflow: OverflowPolicy,
        handle: Option<TransportHandle>,
        stats: Arc<TransportStatsInner>,
        event_senders: Option<EventSenders>,
    ) -> Self {
        let (mailbox_tx, mailbox_rx) = mailbox::channel::<SlotMessage>(capacity);
        let (done, worker_done) = completion::channel();
        let worker = builder(mailbox_rx, done, Arc::clone(&stats));
        spawn(Box::pin(MarkedWorker::new(worker)));
        Self {
            inner: Arc::new(QueuedInner {
                handle,
                overflow,
                mailbox_tx,
                worker_done,
                stats,
                was_saturated: AtomicBool::new(false),
                edge: Mutex::new(()),
                event_senders,
            }),
        }
    }

    /// A handle that waits for the worker without keeping the queue open.
    pub(crate) fn watch(&self) -> WatchedQueue {
        WatchedQueue {
            queue: Arc::downgrade(&self.inner),
            worker_done: self.inner.worker_done.clone(),
        }
    }

    /// Snapshot of this queue's counters.
    pub fn stats(&self) -> TransportStats {
        self.inner.stats.snapshot()
    }

    /// Record whether an offer found the mailbox full, and announce a change.
    fn mark_saturated(&self, saturated: bool) {
        let inner = &self.inner;
        // Keeps the lock off the path where nothing changes.
        if inner.was_saturated.load(Ordering::Relaxed) == saturated {
            return;
        }
        let _edge = inner.edge.lock();
        if inner.was_saturated.swap(saturated, Ordering::Relaxed) != saturated {
            self.emit(|handle| match saturated {
                true => BackpressureEvent::Saturated { handle },
                false => BackpressureEvent::Recovered { handle },
            });
        }
    }

    fn emit(&self, event: impl FnOnce(TransportHandle) -> BackpressureEvent) {
        if let (Some(handle), Some(senders)) = (self.inner.handle, &self.inner.event_senders) {
            emit_event(senders, event(handle));
        }
    }
}

impl Sink<FormattedEntry> for Queued {
    fn offer(&self, entry: FormattedEntry) -> Offer {
        let inner = &self.inner;
        match inner.mailbox_tx.try_push(SlotMessage::Entry(entry)) {
            Ok(()) => {
                inner.stats.dispatched_total.fetch_add(1, Ordering::Relaxed);
                self.mark_saturated(false);
                Offer::Accepted
            }
            Err(TryPushError::Full(msg)) => {
                self.mark_saturated(true);
                match inner.overflow {
                    OverflowPolicy::Block => Offer::Pending(Box::new(PendingPush {
                        queued: Arc::clone(inner),
                        msg,
                    })),
                    OverflowPolicy::DropNewest => {
                        inner.stats.dropped_total.fetch_add(1, Ordering::Relaxed);
                        Offer::Dropped
                    }
                    OverflowPolicy::DropOldest => {
                        match inner
                            .mailbox_tx
                            .force_push_dropping_oldest(msg, SlotMessage::is_droppable)
                        {
                            ForcePush::Pushed => {
                                inner.stats.dispatched_total.fetch_add(1, Ordering::Relaxed);
                                Offer::Accepted
                            }
                            ForcePush::Evicted(_) => {
                                inner.stats.dispatched_total.fetch_add(1, Ordering::Relaxed);
                                inner.stats.dropped_total.fetch_add(1, Ordering::Relaxed);
                                Offer::Accepted
                            }
                            // Mailbox holds only flush/close barriers: the new entry
                            // is the one dropped.
                            ForcePush::Rejected(_) => {
                                inner.stats.dropped_total.fetch_add(1, Ordering::Relaxed);
                                Offer::Dropped
                            }
                            ForcePush::Closed(_) => Offer::Closed,
                        }
                    }
                }
            }
            Err(TryPushError::Closed(_)) => Offer::Closed,
        }
    }

    fn flush(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let (tx, rx) = oneshot::channel();
            // A closing queue takes the barrier too, so this waits for the
            // close.
            if self
                .inner
                .mailbox_tx
                .push_barrier(SlotMessage::Flush(tx), SlotMessage::is_abandoned)
                .is_ok()
            {
                let _ = rx.await;
            }
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.flush().await;
            let _ = self.inner.mailbox_tx.push_last(SlotMessage::Close);
            self.inner.worker_done.wait().await;
        })
    }
}

/// A `Block` queue's claim on the next free mailbox slot.
struct PendingPush {
    queued: Arc<QueuedInner>,
    msg: SlotMessage,
}

impl Pending for PendingPush {
    fn block(self: Box<Self>) -> Settled {
        let PendingPush { queued, msg } = *self;
        // The thread that delivers entries can be the one that makes room in
        // this queue, directly or through other transports and writers.
        let pushed = if is_delivering() {
            match queued.mailbox_tx.try_push(msg) {
                Err(TryPushError::Full(_)) => {
                    queued.stats.dropped_total.fetch_add(1, Ordering::Relaxed);
                    return Settled::Dropped;
                }
                pushed => pushed.is_ok(),
            }
        } else {
            queued.mailbox_tx.push_blocking(msg).is_ok()
        };
        if !pushed {
            return Settled::Closed;
        }
        queued
            .stats
            .dispatched_total
            .fetch_add(1, Ordering::Relaxed);
        Settled::Accepted
    }

    #[cfg(feature = "async-log")]
    fn wait(self: Box<Self>) -> BoxFuture<'static, Settled> {
        Box::pin(async move {
            let PendingPush { queued, msg } = *self;
            // Count a cancellation (future dropped mid-await) unless the send
            // returns first (ADR 0009's cancellation contract).
            let mut guard = CancelGuard::armed(&queued.stats);
            let sent = queued.mailbox_tx.send(msg).await;
            guard.disarm();
            if sent.is_err() {
                return Settled::Closed;
            }
            queued
                .stats
                .dispatched_total
                .fetch_add(1, Ordering::Relaxed);
            Settled::Accepted
        })
    }
}

/// Drop-guard for an async `send`: armed on entry, disarmed when the send
/// returns. If the enclosing future is cancelled while the send is awaiting
/// room, it fires on drop and records the lost entry in `cancelled_total`.
#[cfg(feature = "async-log")]
pub(crate) struct CancelGuard<'a> {
    stats: &'a TransportStatsInner,
    armed: bool,
}

#[cfg(feature = "async-log")]
impl<'a> CancelGuard<'a> {
    pub(crate) fn armed(stats: &'a TransportStatsInner) -> Self {
        Self { stats, armed: true }
    }
    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(feature = "async-log")]
impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.stats.cancelled_total.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use winston_transport::{Medium, TransportResult};

    struct Null;

    impl Transport for Null {
        const MEDIUM: Medium = Medium::Local;

        async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
            Ok(())
        }
    }

    #[test]
    fn closing_ends_the_worker_while_a_clone_is_kept() {
        crate::test_support::finishes(|| {
            let spawner = crate::pipeline::default_spawner();
            let queue = Queued::new(Null, &spawner, 8, OverflowPolicy::Block);
            let kept = queue.clone();
            futures::executor::block_on(queue.close());
            assert!(kept.inner.worker_done.is_done());
        });
    }
}
