use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, RwLock,
    },
};

use futures::channel::mpsc as fmpsc;
use winston_transport::TransportError;

use super::report;
use crate::logger::TransportHandle;

/// Snapshot of a transport's lifetime counters.
///
/// Returned by [`Logger::transport_stats`](crate::Logger::transport_stats).
/// All fields are monotonically non-decreasing. Queue depth is not exposed;
/// derive throughput / drop rate by sampling.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TransportStats {
    /// Entries successfully handed to the transport's mailbox, or accepted by a
    /// direct sink. Under [`DropOldest`](crate::OverflowPolicy::DropOldest) this
    /// includes entries evicted later, which `dropped_total` also counts.
    pub dispatched_total: u64,
    /// Entries dropped at the mailbox boundary because the mailbox was
    /// full and the slot's [`OverflowPolicy`](crate::OverflowPolicy) selected a
    /// drop variant, or because a blocking dispatch found it full on a thread
    /// that [is delivering](crate::is_delivering) another entry and so cannot
    /// wait.
    pub dropped_total: u64,
    /// Entries lost when a `log_async` future was cancelled while this slot
    /// was backpressured — the awaiting `send` dropped before it enqueued.
    /// Distinct from `dropped_total` (policy drops); always 0 for sync `log`
    /// and when the `async-log` feature is off.
    pub cancelled_total: u64,
    /// Entries that reached the transport and were lost because the write
    /// failed. A failed batch counts every entry in it. A failed `flush` or
    /// `close` adds one, because the transport does not report how many entries
    /// it affected. Failed entries are not retried, and the transport keeps
    /// receiving later ones. For a direct sink, the entries it dropped when
    /// [offered](crate::Offer::Dropped) or [waited on](crate::Settled::Dropped);
    /// its failed flushes are not counted.
    pub failed_total: u64,
}

/// The transport call that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransportOp {
    /// A `log` or `log_batch` call. The entries in it are not retried.
    Log,
    /// A `flush` call. [`Logger::flush`](crate::Logger::flush) does not return
    /// this failure.
    Flush,
    /// The `close` call, which is the last call the transport receives.
    Close,
}

impl TransportOp {
    fn as_str(self) -> &'static str {
        match self {
            TransportOp::Log => "log",
            TransportOp::Flush => "flush",
            TransportOp::Close => "close",
        }
    }
}

/// Receives every failed transport call, on the transport's worker, once per
/// call: a failed batch is one report. It runs
/// outside the logger, so it must not log through the logger it observes: each
/// failure would log an entry that fails in turn.
pub type ErrorHook = Arc<dyn Fn(TransportOp, &TransportError) + Send + Sync>;

#[derive(Default)]
pub(crate) struct TransportStatsInner {
    pub(crate) on_error: std::sync::OnceLock<ErrorHook>,
    pub(crate) dispatched_total: AtomicU64,
    pub(crate) dropped_total: AtomicU64,
    pub(crate) cancelled_total: AtomicU64,
    pub(crate) failed_total: AtomicU64,
}

impl TransportStatsInner {
    /// `lost` is how much the failure adds to `failed_total`.
    pub(crate) fn record_failure(&self, op: TransportOp, lost: usize, err: &TransportError) {
        let lost = lost as u64;
        let before = self.failed_total.fetch_add(lost, Ordering::Relaxed);
        let n = before + lost;
        if let Some(hook) = self.on_error.get() {
            hook(op, err);
            return;
        }
        let op = op.as_str();
        // First failure, then once per 1000, so a dead sink does not flood stderr.
        if before == 0 || before / 1000 != n / 1000 {
            report(format_args!(
                "[winston] transport {op} failed (failed_total: {n}): {err}"
            ));
        }
    }

    pub(crate) fn snapshot(&self) -> TransportStats {
        TransportStats {
            dispatched_total: self.dispatched_total.load(Ordering::Relaxed),
            dropped_total: self.dropped_total.load(Ordering::Relaxed),
            cancelled_total: self.cancelled_total.load(Ordering::Relaxed),
            failed_total: self.failed_total.load(Ordering::Relaxed),
        }
    }
}

/// Shared map between the Logger (read-only consumer) and route admission
/// (which inserts on admit, removes on tear-down). Cheap reads via
/// `Arc::clone` on the inner — counter loads happen against the cloned
/// `TransportStatsInner` without holding the map lock.
pub(crate) type TransportStatsMap = Arc<RwLock<HashMap<TransportHandle, Arc<TransportStatsInner>>>>;

/// Edge-triggered notification of per-transport backpressure transitions.
///
/// Subscribe via [`Logger::subscribe_backpressure`](crate::Logger::subscribe_backpressure).
/// A mailbox is checked when an entry is offered to it, and an event marks a
/// change in what entries find: a run of entries that all find it full produces
/// one `Saturated`. A mailbox that stays near capacity can still alternate once
/// for every entry the worker takes. A sink added with
/// [`from_sink`](crate::LoggerTransport::from_sink) emits nothing, even one that
/// queues entries itself. Pair with [`TransportStats`] for steady-state numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BackpressureEvent {
    /// An entry found the slot's mailbox full. The slot's
    /// [`OverflowPolicy`](crate::OverflowPolicy) applies to it and to every later
    /// entry that finds the mailbox full.
    Saturated {
        /// The transport with the full queue. A transport given to the logger's
        /// builder or options gets no handle returned, and this is one way to
        /// learn it.
        handle: TransportHandle,
    },
    /// An entry found room after `Saturated`. Draining alone does not emit this,
    /// so a mailbox that empties while nothing is logged is reported at the next
    /// entry. An entry that a `Block` slot waited to enqueue does not emit it
    /// either.
    Recovered {
        /// The transport whose queue has room again.
        handle: TransportHandle,
    },
}

/// Multi-subscriber broadcast list for `BackpressureEvent`. The fanout
/// prunes disconnected senders on each emit, so dropping the receiver is
/// the only "unsubscribe" needed.
pub(crate) type EventSenders = Arc<Mutex<Vec<fmpsc::UnboundedSender<BackpressureEvent>>>>;

pub(crate) fn emit_event(senders: &EventSenders, event: BackpressureEvent) {
    let mut s = senders.lock().unwrap();
    s.retain(|tx| tx.unbounded_send(event.clone()).is_ok());
}
