//! A bounded queue feeding one worker task that owns a transport.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::channel::oneshot;
use futures::future::BoxFuture;
use futures::StreamExt;
use logform::FormattedEntry;
use winston_transport::{Transport, TransportEntry};

use crate::{
    logger::TransportHandle,
    logger_options::OverflowPolicy,
    mailbox::{self, ForcePush, MailboxReceiver, MailboxSender, TryPushError},
    pipeline::{
        emit_event, owns_thread, BackpressureEvent, EventSenders, SpawnFn, TransportOp,
        TransportStats, TransportStatsInner,
    },
    sink::{Offer, Pending, Sink},
};

/// Starts a transport's worker. Captures the typed transport and erases its
/// type behind a boxed future, so queues of different transports share one type.
pub(crate) type TransportWorkerBuilder = Box<
    dyn FnOnce(
            MailboxReceiver<SlotMessage>,
            oneshot::Sender<()>,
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

/// How long a worker that owns its thread waits on an empty queue before it
/// parks. A worker that parks as soon as the queue empties is woken for almost
/// every entry under steady logging, then reads each one while the producer is
/// still working on the next, and both slow down.
const LINGER: Duration = Duration::from_micros(50);

async fn next_message(mailbox_rx: &mut MailboxReceiver<SlotMessage>) -> Option<SlotMessage> {
    if let Some(msg) = mailbox_rx.try_next() {
        return Some(msg);
    }
    if owns_thread() {
        mailbox_rx.linger(LINGER);
    }
    mailbox_rx.next().await
}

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
}

/// The worker: owns the transport and drains the mailbox in order, one entry
/// at a time. An error from the transport is counted and reported and the
/// worker continues, so one failed write never ends the transport. `Flush`
/// runs the transport's `flush` after every earlier entry has been written.
/// `Close` runs `close` and ends the worker; a mailbox closed without `Close`
/// is treated the same way.
async fn worker<E: TransportEntry, T: Transport<E>>(
    mut transport: T,
    mut mailbox_rx: MailboxReceiver<SlotMessage>,
    done: oneshot::Sender<()>,
    stats: Arc<TransportStatsInner>,
) {
    // A barrier read while collecting a batch is handled after the batch.
    let mut carried = None;
    loop {
        let msg = match carried.take() {
            Some(msg) => msg,
            None => match next_message(&mut mailbox_rx).await {
                Some(msg) => msg,
                None => break,
            },
        };
        match msg {
            SlotMessage::Entry(entry) => {
                let first = E::from_formatted(entry);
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
                            transport.log_batch(batch).await
                        }
                        Some(barrier) => {
                            carried = Some(barrier);
                            transport.log(first).await
                        }
                    }
                };
                if let Err(err) = result {
                    stats.record_failure(TransportOp::Log, &err);
                }
            }
            SlotMessage::Flush(ack) => {
                if let Err(err) = transport.flush().await {
                    stats.record_failure(TransportOp::Flush, &err);
                }
                let _ = ack.send(());
            }
            SlotMessage::Close => break,
        }
    }
    if let Err(err) = transport.close().await {
        stats.record_failure(TransportOp::Close, &err);
    }
    let _ = done.send(());
}

struct QueuedInner {
    handle: Option<TransportHandle>,
    overflow: OverflowPolicy,
    mailbox_tx: MailboxSender<SlotMessage>,
    /// Resolves when the worker has exited. Taken by the first `close`.
    worker_done: parking_lot::Mutex<Option<oneshot::Receiver<()>>>,
    stats: Arc<TransportStatsInner>,
    /// Edge-trigger state for `BackpressureEvent`. Not synchronised across
    /// concurrent producers: the swap on every push gives at least one
    /// `Saturated` per transition, with duplicates bounded by producer count.
    was_saturated: AtomicBool,
    event_senders: Option<EventSenders>,
}

/// A sink that queues entries in a bounded mailbox and writes them on a worker
/// task that owns the transport.
///
/// A full mailbox applies the [`OverflowPolicy`]: `Block` returns
/// [`Offer::Pending`], the drop policies discard an entry. Cloning shares the
/// queue.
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
        let (done_tx, done_rx) = oneshot::channel();
        spawn(builder(mailbox_rx, done_tx, Arc::clone(&stats)));
        Self {
            inner: Arc::new(QueuedInner {
                handle,
                overflow,
                mailbox_tx,
                worker_done: parking_lot::Mutex::new(Some(done_rx)),
                stats,
                was_saturated: AtomicBool::new(false),
                event_senders,
            }),
        }
    }

    /// Snapshot of this queue's counters.
    pub fn stats(&self) -> TransportStats {
        self.inner.stats.snapshot()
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
                if inner.was_saturated.swap(false, Ordering::Relaxed) {
                    self.emit(|handle| BackpressureEvent::Recovered { handle });
                }
                Offer::Accepted
            }
            Err(TryPushError::Full(msg)) => {
                if !inner.was_saturated.swap(true, Ordering::Relaxed) {
                    self.emit(|handle| BackpressureEvent::Saturated { handle });
                }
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
            // `push_blocking` rather than `try_push`, so the barrier always
            // lands, even when the mailbox is full.
            if self
                .inner
                .mailbox_tx
                .push_blocking(SlotMessage::Flush(tx))
                .is_ok()
            {
                let _ = rx.await;
            }
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.flush().await;
            let _ = self.inner.mailbox_tx.push_blocking(SlotMessage::Close);
            let done = self.inner.worker_done.lock().take();
            if let Some(done) = done {
                let _ = done.await;
            }
        })
    }
}

/// A `Block` queue's claim on the next free mailbox slot.
struct PendingPush {
    queued: Arc<QueuedInner>,
    msg: SlotMessage,
}

impl Pending for PendingPush {
    fn block(self: Box<Self>) {
        let PendingPush { queued, msg } = *self;
        if queued.mailbox_tx.push_blocking(msg).is_ok() {
            queued
                .stats
                .dispatched_total
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    #[cfg(feature = "async-log")]
    fn wait(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let PendingPush { queued, msg } = *self;
            // Count a cancellation (future dropped mid-await) unless the send
            // returns first (ADR 0009's cancellation contract).
            let mut guard = CancelGuard::armed(&queued.stats);
            let sent = queued.mailbox_tx.send(msg).await;
            guard.disarm();
            if sent.is_ok() {
                queued
                    .stats
                    .dispatched_total
                    .fetch_add(1, Ordering::Relaxed);
            }
        })
    }
}

/// Drop-guard for an async `send`: armed on entry, disarmed when the send
/// returns. If the enclosing future is cancelled while the send is awaiting
/// room, it fires on drop and records the lost entry in `cancelled_total`.
#[cfg(feature = "async-log")]
struct CancelGuard<'a> {
    stats: &'a TransportStatsInner,
    armed: bool,
}

#[cfg(feature = "async-log")]
impl<'a> CancelGuard<'a> {
    fn armed(stats: &'a TransportStatsInner) -> Self {
        Self { stats, armed: true }
    }
    fn disarm(&mut self) {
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
