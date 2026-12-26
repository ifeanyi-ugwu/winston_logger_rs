use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures::stream::Stream;
use futures::task::AtomicWaker;
use parking_lot::{Condvar, Mutex, MutexGuard};

#[cfg(feature = "async-log")]
use event_listener::Event;

/// How many messages the consumer takes before it wakes parked producers. A
/// wake for each one costs a thread switch per message once the queue is full.
const WAKE_BATCH: usize = 64;

/// The longest a batch is allowed to form. A consumer slower than this wakes
/// producers on every message.
const WAKE_AFTER: Duration = Duration::from_millis(1);

struct State<T> {
    queue: VecDeque<T>,
    /// The last message is in. Only barriers are accepted after it.
    sealed: bool,
    /// Producers parked on `producer_condvar`.
    parked: usize,
    /// Messages taken, and time passed, since parked producers were last woken.
    taken: usize,
    since: Instant,
}

/// A bounded SPSC mailbox tailored to the per-transport pump.
///
/// `fmpsc::channel` is unsuitable here for two reasons:
/// - Its capacity is `buffer + num_senders`, so any `Sender::clone` inflates
///   the bound. The fanout's per-dispatch borrow pattern would have either
///   to never clone (awkward with `&self`) or accept a defeated cap.
/// - It has no "drop oldest, push newest" primitive, which `OverflowPolicy::
///   DropOldest` requires.
///
/// The **consumer** side is single — one pump owns the receiver
/// (`poll_next(&mut self)`), so the `consumer_waker` `AtomicWaker`'s single slot
/// is correct by construction. The **producer** side is *not* single:
/// `MailboxSender` takes `&self` and serialises concurrent callers on the
/// internal `Mutex`, so many threads (and, under `async-log`, many tasks) push
/// through one sender. It is single-consumer / multi-producer despite the "SPSC"
/// lineage, and `MailboxSender` is deliberately not `Clone`.
///
/// Capacity is fixed and binds entries only. A barrier or the last message is
/// taken at once even when the queue is full, because its sender awaits an
/// answer and must not park its thread for it. The queue can exceed `capacity`
/// by one barrier per caller that is waiting for one: a caller that gave up
/// leaves its barrier behind, and the next barrier removes it.
///
/// For entries it supports a non-blocking `try_push`, a synchronous
/// `push_blocking` that parks the calling thread on a `Condvar` when full, a
/// drop-oldest `force_push` that overwrites the head, and — under the
/// `async-log` feature — an async `send` that yields the *task* until room frees.
/// Parked sync producers wait on the `Condvar`; parked async producers wait on an
/// `event_listener::Event` (a fair multi-waiter primitive — a single `AtomicWaker`
/// would clobber concurrent async producers, which is why the producer-side
/// `AtomicWaker` was replaced). Closing the sender drains-then-ends the receiver;
/// dropping the receiver discards what is still queued and unblocks any waiting
/// producer with an error.
pub(crate) struct MailboxInner<T> {
    state: Mutex<State<T>>,
    capacity: usize,
    consumer_waker: AtomicWaker,
    producer_condvar: Condvar,
    /// Async producers parked in `send` wait here. A fair multi-waiter
    /// primitive; the single-slot `AtomicWaker` it replaced could hold only one
    /// registrant and clobbered concurrent async producers.
    #[cfg(feature = "async-log")]
    room: Event,
    /// Sender dropped — consumer's `poll_next` returns `None` after draining.
    closed: AtomicBool,
    /// Receiver dropped — producer's `push_blocking` / `send` return Err. Set
    /// and read under the `state` lock, so nothing is queued once it is set and
    /// a producer cannot miss the wake that follows.
    receiver_dropped: AtomicBool,
}

pub(crate) struct MailboxSender<T> {
    inner: Arc<MailboxInner<T>>,
}

pub(crate) struct MailboxReceiver<T> {
    inner: Arc<MailboxInner<T>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TryPushError<T> {
    Full(T),
    Closed(T),
}

/// Outcome of [`MailboxSender::force_push_dropping_oldest`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ForcePush<T> {
    /// Queue had room; nothing evicted.
    Pushed,
    /// Queue was full; the returned message was evicted to make room.
    Evicted(T),
    /// Queue was full of messages that must not be evicted; the new message
    /// was not pushed.
    Rejected(T),
    /// The mailbox is sealed or the receiver dropped.
    Closed(T),
}

#[derive(Debug)]
pub(crate) struct SendError<T>(#[allow(dead_code)] pub T);

pub(crate) fn channel<T>(capacity: usize) -> (MailboxSender<T>, MailboxReceiver<T>) {
    let inner = Arc::new(MailboxInner {
        state: Mutex::new(State {
            queue: VecDeque::with_capacity(capacity.max(1)),
            sealed: false,
            parked: 0,
            taken: 0,
            since: Instant::now(),
        }),
        capacity: capacity.max(1),
        consumer_waker: AtomicWaker::new(),
        producer_condvar: Condvar::new(),
        #[cfg(feature = "async-log")]
        room: Event::new(),
        closed: AtomicBool::new(false),
        receiver_dropped: AtomicBool::new(false),
    });
    (
        MailboxSender {
            inner: Arc::clone(&inner),
        },
        MailboxReceiver { inner },
    )
}

impl<T> MailboxSender<T> {
    /// Non-blocking push. Returns `Full(msg)` if the queue is at capacity,
    /// `Closed(msg)` if the receiver dropped.
    ///
    /// `&self` is safe because the internal `Mutex<VecDeque>` serialises
    /// concurrent callers; the SPSC contract is preserved by not exposing
    /// `Clone` on `MailboxSender`. Lets callers hold `&MailboxSender`
    /// through a `RwLock` read lock without escalating to `&mut`.
    pub(crate) fn try_push(&self, msg: T) -> Result<(), TryPushError<T>> {
        let mut state = self.inner.state.lock();
        if state.sealed || self.inner.receiver_dropped.load(Ordering::Acquire) {
            return Err(TryPushError::Closed(msg));
        }
        if state.queue.len() >= self.inner.capacity {
            return Err(TryPushError::Full(msg));
        }
        state.queue.push_back(msg);
        drop(state);
        self.inner.consumer_waker.wake();
        Ok(())
    }

    /// Non-blocking push for `DropOldest`: when full, evicts the oldest message
    /// `droppable` accepts and pushes `msg`. Messages `droppable` rejects
    /// (control messages) are never evicted; when the queue holds nothing
    /// droppable, `msg` is handed back as [`ForcePush::Rejected`].
    pub(crate) fn force_push_dropping_oldest(
        &self,
        msg: T,
        droppable: impl Fn(&T) -> bool,
    ) -> ForcePush<T> {
        let mut state = self.inner.state.lock();
        if state.sealed || self.inner.receiver_dropped.load(Ordering::Acquire) {
            return ForcePush::Closed(msg);
        }
        let mut evicted = None;
        if state.queue.len() >= self.inner.capacity {
            match state.queue.iter().position(droppable) {
                Some(idx) => evicted = state.queue.remove(idx),
                None => return ForcePush::Rejected(msg),
            }
        }
        state.queue.push_back(msg);
        drop(state);
        self.inner.consumer_waker.wake();
        match evicted {
            Some(old) => ForcePush::Evicted(old),
            None => ForcePush::Pushed,
        }
    }

    /// Synchronous push that parks the calling thread on a `Condvar` when
    /// the queue is full. Returns `Err(SendError(msg))` if the mailbox is
    /// sealed, or the receiver drops while the push is waiting.
    ///
    /// Designed for the sync `logger.log()` caller path under
    /// `OverflowPolicy::Block`.
    pub(crate) fn push_blocking(&self, msg: T) -> Result<(), SendError<T>> {
        let capacity = self.inner.capacity;
        let receiver_dropped = &self.inner.receiver_dropped;
        let mut state = self.inner.state.lock();
        while state.queue.len() >= capacity
            && !state.sealed
            && !receiver_dropped.load(Ordering::Acquire)
        {
            if state.parked == 0 {
                state.taken = 0;
                state.since = Instant::now();
            }
            state.parked += 1;
            self.inner.producer_condvar.wait(&mut state);
            state.parked -= 1;
        }
        // Checked after the wait: the mailbox can be sealed while parked.
        if state.sealed || receiver_dropped.load(Ordering::Acquire) {
            return Err(SendError(msg));
        }
        state.queue.push_back(msg);
        drop(state);
        self.inner.consumer_waker.wake();
        Ok(())
    }

    /// Push a barrier without waiting for room. A sealed mailbox still takes
    /// it. Removes the queued messages that `abandoned` accepts. Errors only if
    /// the receiver dropped.
    pub(crate) fn push_barrier(
        &self,
        msg: T,
        abandoned: impl Fn(&T) -> bool,
    ) -> Result<(), SendError<T>> {
        let mut state = self.inner.state.lock();
        if self.inner.receiver_dropped.load(Ordering::Acquire) {
            return Err(SendError(msg));
        }
        let before = state.queue.len();
        state.queue.retain(|queued| !abandoned(queued));
        let removed = before - state.queue.len();
        state.queue.push_back(msg);
        drop(state);
        self.inner.consumer_waker.wake();
        // Parked producers count on the messages that were ahead of them to
        // complete a wake batch, and some of those are gone.
        if removed > 0 {
            self.inner.producer_condvar.notify_all();
            #[cfg(feature = "async-log")]
            self.inner.room.notify_additional(removed);
        }
        Ok(())
    }

    /// Push the last message without waiting for room. Only barriers are
    /// accepted after it, and waiting producers are refused. Errors if the
    /// mailbox is already sealed or the receiver dropped.
    pub(crate) fn push_last(&self, msg: T) -> Result<(), SendError<T>> {
        let mut state = self.inner.state.lock();
        if state.sealed || self.inner.receiver_dropped.load(Ordering::Acquire) {
            return Err(SendError(msg));
        }
        state.sealed = true;
        state.queue.push_back(msg);
        drop(state);
        self.inner.consumer_waker.wake();
        // The consumer wakes producers as it takes messages. It can be stuck on
        // one, and fewer can be left than there are async producers waiting.
        self.inner.producer_condvar.notify_all();
        #[cfg(feature = "async-log")]
        self.inner.room.notify(usize::MAX);
        Ok(())
    }

    /// Async push that awaits room, yielding the task (not parking the thread)
    /// while a `Block`-policy mailbox is full. Errors if the mailbox is sealed
    /// or the receiver drops.
    ///
    /// Cancellation-safe: dropping the returned future before it resolves
    /// abandons the send — the entry is not enqueued (ADR 0009's cancellation
    /// contract). A push only commits inside `try_push` under the queue lock, so
    /// a cancelled future never leaves a half-enqueued entry.
    #[cfg(feature = "async-log")]
    pub(crate) async fn send(&self, mut msg: T) -> Result<(), SendError<T>> {
        loop {
            match self.try_push(msg) {
                Ok(()) => return Ok(()),
                Err(TryPushError::Closed(m)) => return Err(SendError(m)),
                Err(TryPushError::Full(m)) => msg = m,
            }
            // Register interest *before* the final re-check, so a `notify` fired
            // between the failed `try_push` above and here is not missed: if the
            // slot freed in that window, the re-check pushes; otherwise the
            // listener is already queued to catch the next `notify`.
            let listener = self.inner.room.listen();
            match self.try_push(msg) {
                Ok(()) => return Ok(()),
                Err(TryPushError::Closed(m)) => return Err(SendError(m)),
                Err(TryPushError::Full(m)) => msg = m,
            }
            listener.await;
        }
    }
}

impl<T> Drop for MailboxSender<T> {
    fn drop(&mut self) {
        self.inner.closed.store(true, Ordering::Release);
        self.inner.consumer_waker.wake();
    }
}

impl<T> MailboxReceiver<T> {
    /// Takes the oldest message and wakes parked producers when a batch is
    /// due. A producer parks only while the queue holds `capacity` messages or
    /// more, which is enough to complete any batch.
    fn pop(&self, mut state: MutexGuard<'_, State<T>>) -> Option<T> {
        let msg = state.queue.pop_front()?;
        let inner = &self.inner;
        let mut wake = false;
        if state.parked > 0 {
            state.taken += 1;
            wake = state.taken >= WAKE_BATCH.min(inner.capacity)
                || state.since.elapsed() >= WAKE_AFTER;
            if wake {
                state.taken = 0;
                state.since = Instant::now();
            }
        }
        drop(state);
        if wake {
            inner.producer_condvar.notify_all();
        }
        // One freed slot → wake exactly one more parked async producer
        // (additive, so a burst of pops releases a matching burst of
        // producers rather than collapsing to a single wake).
        #[cfg(feature = "async-log")]
        inner.room.notify_additional(1);
        Some(msg)
    }

    /// Pops the next queued message without waiting, freeing its slot.
    pub(crate) fn try_next(&mut self) -> Option<T> {
        self.pop(self.inner.state.lock())
    }
}

impl<T> Stream for MailboxReceiver<T> {
    type Item = T;
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<T>> {
        let this = self.get_mut();
        let state = this.inner.state.lock();
        if !state.queue.is_empty() {
            return Poll::Ready(this.pop(state));
        }
        if this.inner.closed.load(Ordering::Acquire) {
            return Poll::Ready(None);
        }
        drop(state);
        this.inner.consumer_waker.register(cx.waker());
        let state = this.inner.state.lock();
        if !state.queue.is_empty() {
            return Poll::Ready(this.pop(state));
        }
        if this.inner.closed.load(Ordering::Acquire) {
            return Poll::Ready(None);
        }
        Poll::Pending
    }
}

impl<T> Drop for MailboxReceiver<T> {
    fn drop(&mut self) {
        // The sender keeps the queue alive, and a queued message can hold the
        // ack its producer is waiting on.
        let unread = {
            let mut state = self.inner.state.lock();
            self.inner.receiver_dropped.store(true, Ordering::Release);
            std::mem::take(&mut state.queue)
        };
        drop(unread);
        // Unblock any producer parked in `push_blocking` or async `send`.
        self.inner.producer_condvar.notify_all();
        #[cfg(feature = "async-log")]
        self.inner.room.notify(usize::MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::finishes;
    use futures::executor::block_on;
    use futures::StreamExt;

    #[test]
    fn try_push_succeeds_until_full() {
        let (tx, _rx) = channel::<u32>(2);
        assert!(tx.try_push(1).is_ok());
        assert!(tx.try_push(2).is_ok());
        assert!(matches!(tx.try_push(3), Err(TryPushError::Full(3))));
    }

    #[test]
    fn force_push_evicts_oldest() {
        let (tx, mut rx) = channel::<u32>(2);
        tx.try_push(1).unwrap();
        tx.try_push(2).unwrap();
        assert_eq!(
            tx.force_push_dropping_oldest(3, |_| true),
            ForcePush::Evicted(1)
        );
        let drained: Vec<u32> = block_on(async {
            let mut v = Vec::new();
            v.push(rx.next().await.unwrap());
            v.push(rx.next().await.unwrap());
            v
        });
        assert_eq!(drained, vec![2, 3]);
    }

    #[test]
    fn force_push_when_not_full_drops_nothing() {
        let (tx, _rx) = channel::<u32>(4);
        assert_eq!(
            tx.force_push_dropping_oldest(1, |_| true),
            ForcePush::Pushed
        );
        assert_eq!(
            tx.force_push_dropping_oldest(2, |_| true),
            ForcePush::Pushed
        );
    }

    #[test]
    fn force_push_never_evicts_a_non_droppable_message() {
        // 0 stands in for a control message (flush/close barrier).
        let (tx, mut rx) = channel::<u32>(2);
        tx.try_push(0).unwrap();
        tx.try_push(7).unwrap();
        let droppable = |m: &u32| *m != 0;
        assert_eq!(
            tx.force_push_dropping_oldest(8, droppable),
            ForcePush::Evicted(7)
        );
        let drained: Vec<u32> =
            block_on(async { vec![rx.next().await.unwrap(), rx.next().await.unwrap()] });
        assert_eq!(drained, vec![0, 8]);
    }

    #[test]
    fn force_push_rejects_when_only_control_messages_are_queued() {
        let (tx, _rx) = channel::<u32>(1);
        tx.try_push(0).unwrap();
        assert_eq!(
            tx.force_push_dropping_oldest(5, |m| *m != 0),
            ForcePush::Rejected(5)
        );
    }

    #[test]
    fn receiver_returns_none_after_sender_dropped() {
        let (tx, mut rx) = channel::<u32>(2);
        tx.try_push(7).unwrap();
        drop(tx);
        block_on(async {
            assert_eq!(rx.next().await, Some(7));
            assert_eq!(rx.next().await, None);
        });
    }

    #[cfg(feature = "async-log")]
    #[test]
    fn async_send_awaits_room_then_succeeds() {
        // Producer fills, consumer pops, the awaiting send sees room and completes.
        let (tx, mut rx) = channel::<u32>(1);
        tx.try_push(1).unwrap();

        let result = block_on(async {
            let send_fut = tx.send(2);
            futures::pin_mut!(send_fut);

            let popped = rx.next().await.unwrap();
            assert_eq!(popped, 1);
            // Room freed by the pop; the send now completes.
            send_fut.await
        });
        assert!(result.is_ok());
    }

    #[cfg(feature = "async-log")]
    #[test]
    fn async_send_wakes_multiple_concurrent_producers() {
        // Two async producers park on a full capacity-1 mailbox. The single-slot
        // `AtomicWaker` this path replaced would clobber one registration and
        // hang it; the event-listener waiter wakes both — one per freed slot, in
        // FIFO order.
        let (tx, mut rx) = channel::<u32>(1);
        tx.try_push(100).unwrap(); // fill to capacity

        block_on(async {
            let p1 = tx.send(1);
            let p2 = tx.send(2);
            let drain = async {
                let mut got = Vec::new();
                for _ in 0..3 {
                    got.push(rx.next().await.unwrap());
                }
                got
            };
            let (r1, r2, got) = futures::join!(p1, p2, drain);
            assert!(r1.is_ok());
            assert!(r2.is_ok());
            // Pre-fill drains first, then the two producers in FIFO wake order.
            assert_eq!(got, vec![100, 1, 2]);
        });
    }

    #[test]
    fn push_blocking_waits_for_room_then_pushes() {
        let (tx, mut rx) = channel::<u32>(1);
        tx.try_push(1).unwrap();

        // Producer thread parks in push_blocking; main thread pops, which
        // notifies the condvar and wakes the producer.
        let producer = std::thread::spawn(move || tx.push_blocking(2));

        // Give the producer thread time to enter the wait.
        std::thread::sleep(std::time::Duration::from_millis(50));

        let popped = block_on(async { rx.next().await });
        assert_eq!(popped, Some(1));

        let push_result = producer.join().unwrap();
        assert!(push_result.is_ok());

        // The producer's value should now be queued.
        let next = block_on(async { rx.next().await });
        assert_eq!(next, Some(2));
    }

    #[test]
    fn a_parked_producer_is_woken_before_a_slow_consumer_completes_a_batch() {
        let (tx, mut rx) = channel::<u32>(WAKE_BATCH * 2);
        for i in 0..WAKE_BATCH * 2 {
            tx.try_push(i as u32).unwrap();
        }
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || done_tx.send(tx.push_blocking(0).is_ok()));

        std::thread::sleep(Duration::from_millis(50));
        rx.try_next().unwrap();

        assert_eq!(done_rx.recv_timeout(Duration::from_secs(60)), Ok(true));
    }

    #[test]
    fn every_parked_producer_finishes_while_the_consumer_drains() {
        const PRODUCERS: u32 = 4;
        const EACH: u32 = 2_000;
        let (tx, mut rx) = channel::<u32>(WAKE_BATCH * 2);
        let tx = Arc::new(tx);
        let producers: Vec<_> = (0..PRODUCERS)
            .map(|_| {
                let tx = Arc::clone(&tx);
                std::thread::spawn(move || {
                    for i in 0..EACH {
                        tx.push_blocking(i).unwrap();
                    }
                })
            })
            .collect();

        block_on(async {
            for _ in 0..PRODUCERS * EACH {
                rx.next().await.unwrap();
            }
        });
        for producer in producers {
            producer.join().unwrap();
        }
    }

    #[test]
    fn push_blocking_returns_err_when_receiver_dropped_while_waiting() {
        let (tx, rx) = channel::<u32>(1);
        tx.try_push(1).unwrap();

        let producer = std::thread::spawn(move || tx.push_blocking(2));

        // Let the producer park, then drop the receiver to wake it with err.
        std::thread::sleep(std::time::Duration::from_millis(50));
        drop(rx);

        let push_result = producer.join().unwrap();
        assert!(matches!(push_result, Err(SendError(2))));
    }

    #[test]
    fn a_sealed_mailbox_takes_barriers_only() {
        finishes(|| {
            let (tx, mut rx) = channel::<u32>(4);
            tx.push_last(1).unwrap();

            assert!(matches!(tx.try_push(2), Err(TryPushError::Closed(2))));
            assert_eq!(
                tx.force_push_dropping_oldest(3, |_| true),
                ForcePush::Closed(3)
            );
            assert!(tx.push_blocking(4).is_err());
            assert!(tx.push_barrier(5, |_| false).is_ok());
            assert_eq!(
                [rx.try_next(), rx.try_next(), rx.try_next()],
                [Some(1), Some(5), None]
            );
        });
    }

    #[test]
    fn a_producer_parked_when_the_mailbox_is_sealed_is_refused() {
        finishes(|| {
            let (tx, mut rx) = channel::<u32>(1);
            tx.try_push(1).unwrap();
            let tx = Arc::new(tx);
            let producer = std::thread::spawn({
                let tx = Arc::clone(&tx);
                move || tx.push_blocking(2).is_ok()
            });
            std::thread::sleep(Duration::from_millis(50));
            tx.push_last(3).unwrap();

            assert_eq!(rx.try_next(), Some(1));
            assert_eq!(rx.try_next(), Some(3));
            assert!(!producer.join().unwrap());
            assert_eq!(rx.try_next(), None);
        });
    }

    #[test]
    fn barriers_enter_a_full_queue_and_entries_still_wait_for_room() {
        finishes(|| {
            let (tx, mut rx) = channel::<u32>(1);
            tx.try_push(1).unwrap();
            tx.push_barrier(2, |_| false).unwrap();
            tx.push_barrier(3, |_| false).unwrap();

            for expected in [1, 2] {
                assert!(matches!(tx.try_push(4), Err(TryPushError::Full(4))));
                assert_eq!(rx.try_next(), Some(expected));
            }
            assert_eq!(rx.try_next(), Some(3));
            assert!(tx.try_push(4).is_ok());
        });
    }

    /// Barriers past the capacity make a batch wake producers that then find
    /// the queue still full, and each must be woken again.
    #[test]
    fn parked_producers_finish_while_barriers_overfill_the_queue() {
        const EACH: u32 = 2_000;
        let (tx, mut rx) = channel::<u32>(4);
        let tx = Arc::new(tx);
        let mut senders = Vec::new();
        for barriers in [false, false, true, true] {
            let tx = Arc::clone(&tx);
            senders.push(std::thread::spawn(move || {
                for i in 0..EACH {
                    match barriers {
                        true => tx.push_barrier(i, |_| false).unwrap(),
                        false => tx.push_blocking(i).unwrap(),
                    }
                }
            }));
        }
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            block_on(async {
                for _ in 0..4 * EACH {
                    rx.next().await.unwrap();
                }
            });
            done_tx.send(()).unwrap();
        });
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(20)), Ok(()));
        for sender in senders {
            sender.join().unwrap();
        }
    }

    #[cfg(feature = "async-log")]
    #[test]
    fn waiting_async_producers_finish_while_barriers_overfill_the_queue() {
        const EACH: u32 = 500;
        let (tx, mut rx) = channel::<u32>(2);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let produce = |barriers: bool| {
                let tx = &tx;
                async move {
                    for i in 0..EACH {
                        if barriers {
                            tx.push_barrier(i, |_| false).unwrap();
                            // Lets the consumer take some before the next one.
                            if i % 7 == 0 {
                                yield_once().await;
                            }
                        } else {
                            tx.send(i).await.unwrap();
                        }
                    }
                }
            };
            let drain = async {
                for _ in 0..5 * EACH {
                    rx.next().await.unwrap();
                    yield_once().await;
                }
            };
            block_on(async {
                futures::join!(
                    produce(false),
                    produce(false),
                    produce(false),
                    produce(false),
                    produce(true),
                    drain
                )
            });
            done_tx.send(()).unwrap();
        });
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(20)), Ok(()));
    }

    #[cfg(feature = "async-log")]
    async fn yield_once() {
        let mut yielded = false;
        futures::future::poll_fn(|cx| {
            if std::mem::replace(&mut yielded, true) {
                return Poll::Ready(());
            }
            cx.waker().wake_by_ref();
            Poll::Pending
        })
        .await
    }

    #[test]
    fn removing_abandoned_barriers_wakes_a_parked_producer() {
        finishes(|| {
            let (tx, _rx) = channel::<u32>(2);
            tx.push_barrier(0, |_| false).unwrap();
            tx.push_barrier(0, |_| false).unwrap();
            let tx = Arc::new(tx);
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            std::thread::spawn({
                let tx = Arc::clone(&tx);
                move || done_tx.send(tx.push_blocking(1).is_ok())
            });
            std::thread::sleep(Duration::from_millis(50));

            tx.push_barrier(2, |queued| *queued == 0).unwrap();

            assert_eq!(done_rx.recv_timeout(Duration::from_secs(60)), Ok(true));
        });
    }

    #[test]
    fn sealing_refuses_parked_producers_at_once() {
        finishes(|| {
            let (tx, _rx) = channel::<u32>(1);
            tx.try_push(0).unwrap();
            let tx = Arc::new(tx);
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            for i in 0..3 {
                let (tx, done_tx) = (Arc::clone(&tx), done_tx.clone());
                std::thread::spawn(move || done_tx.send(tx.push_blocking(i).is_err()));
            }
            while tx.inner.state.lock().parked < 3 {
                std::thread::yield_now();
            }

            tx.push_last(9).unwrap();

            for _ in 0..3 {
                assert_eq!(done_rx.recv(), Ok(true));
            }
        });
    }

    #[cfg(feature = "async-log")]
    #[test]
    fn sealing_refuses_waiting_async_producers_at_once() {
        use futures::FutureExt;
        use std::future::Future;
        use std::sync::atomic::AtomicUsize;

        struct Woken(AtomicUsize);
        impl std::task::Wake for Woken {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let (tx, _rx) = channel::<u32>(1);
        tx.try_push(0).unwrap();
        let mut waiting: Vec<_> = (0..3).map(|i| Box::pin(tx.send(i))).collect();
        let woken = Arc::new(Woken(AtomicUsize::new(0)));
        let waker = Arc::clone(&woken).into();
        let mut cx = Context::from_waker(&waker);
        for send in &mut waiting {
            assert!(send.as_mut().poll(&mut cx).is_pending());
        }

        tx.push_last(9).unwrap();

        assert_eq!(woken.0.load(Ordering::SeqCst), 3);
        for send in waiting {
            assert!(matches!(send.now_or_never(), Some(Err(_))));
        }
    }

    #[test]
    fn try_push_returns_closed_after_receiver_dropped() {
        let (tx, rx) = channel::<u32>(2);
        drop(rx);
        assert!(matches!(tx.try_push(1), Err(TryPushError::Closed(1))));
    }
}
