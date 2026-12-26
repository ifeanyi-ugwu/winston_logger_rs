//! Marks the threads that are running an output path.

use std::{
    cell::Cell,
    future::Future,
    pin::Pin,
    task::{Context, Poll},
    thread::LocalKey,
};

use futures::future::BoxFuture;

thread_local! {
    /// The thread is polling or dropping a queue's worker.
    static IN_WORKER: Cell<bool> = const { Cell::new(false) };
    /// The thread is inside a direct sink's writer and holds its lock.
    static IN_WRITER: Cell<bool> = const { Cell::new(false) };
    /// The thread is polling the `close` of a logger's direct sink.
    static IN_CLOSE: Cell<bool> = const { Cell::new(false) };
}

/// Whether the current thread is delivering an entry: running a transport on
/// its queue's worker, or writing to a [`WriteSink`](crate::WriteSink).
///
/// An entry logged while this is `true` comes from the output path itself, for
/// example from an HTTP client that emits `tracing` events. A bridge that feeds
/// a [`Logger`](crate::Logger) or a [`Sink`](crate::Sink) from another logging
/// API can check it to leave such entries out, so that one write does not cause
/// the next. A custom [`Pending`](crate::Pending) must not park the thread while
/// it is `true`, because the thread can be the one that makes room.
///
/// The worker of every [`Queued`](crate::Queued) is covered, whatever its
/// spawner, through the transport's `log`, `flush`, `close` and drop, and the
/// `on_error` hook. Work that a transport hands to another thread or task is not.
///
/// ```
/// use winston::{is_delivering, Logger, Medium, Transport, TransportResult};
/// use winston::format::{FormattedEntry, LogInfo};
///
/// struct Probe;
///
/// impl Transport for Probe {
///     const MEDIUM: Medium = Medium::Local;
///
///     async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
///         assert!(is_delivering());
///         Ok(())
///     }
/// }
///
/// let logger = Logger::builder().transport(Probe).build();
/// logger.log(LogInfo::new("info", "hello"));
/// assert!(!is_delivering());
/// logger.close();
/// ```
pub fn is_delivering() -> bool {
    IN_WORKER.get() || in_writer()
}

/// Whether the current thread is inside a direct sink's writer.
pub(crate) fn in_writer() -> bool {
    IN_WRITER.get()
}

/// Whether the current thread is polling the `close` of a direct sink, which is
/// part of a close that others wait for.
pub(crate) fn in_close() -> bool {
    IN_CLOSE.get()
}

/// Polls the `close` of a direct sink with [`in_close`] set.
pub(crate) async fn mark_close(mut close: BoxFuture<'_, ()>) {
    futures::future::poll_fn(|cx| {
        let _mark = Mark::set(&IN_CLOSE);
        close.as_mut().poll(cx)
    })
    .await
}

/// Sets a flag until dropped, then restores what it was, on a panic too.
pub(crate) struct Mark {
    flag: &'static LocalKey<Cell<bool>>,
    outer: bool,
}

impl Mark {
    fn set(flag: &'static LocalKey<Cell<bool>>) -> Self {
        Self {
            flag,
            outer: flag.replace(true),
        }
    }

    pub(crate) fn writer() -> Self {
        Self::set(&IN_WRITER)
    }
}

impl Drop for Mark {
    fn drop(&mut self) {
        self.flag.set(self.outer);
    }
}

/// A worker whose polls and drop run marked. An executor that shuts down drops
/// the worker unfinished, and its transport can log from `Drop`.
pub(crate) struct MarkedWorker(Option<BoxFuture<'static, ()>>);

impl MarkedWorker {
    pub(crate) fn new(worker: BoxFuture<'static, ()>) -> Self {
        Self(Some(worker))
    }
}

impl Future for MarkedWorker {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let _mark = Mark::set(&IN_WORKER);
        match &mut self.0 {
            Some(worker) => worker.as_mut().poll(cx),
            None => Poll::Ready(()),
        }
    }
}

impl Drop for MarkedWorker {
    fn drop(&mut self) {
        let _mark = Mark::set(&IN_WORKER);
        self.0 = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;
    use std::panic::{catch_unwind, AssertUnwindSafe};

    #[test]
    fn a_worker_is_marked_while_polled_and_while_dropped() {
        struct OnDrop;
        impl Drop for OnDrop {
            fn drop(&mut self) {
                assert!(is_delivering());
            }
        }
        let mut worker = MarkedWorker::new(Box::pin(async {
            let _on_drop = OnDrop;
            assert!(is_delivering());
            futures::future::pending::<()>().await;
        }));

        assert!((&mut worker).now_or_never().is_none());
        assert!(!is_delivering(), "marked between polls");
        drop(worker);
        assert!(!is_delivering(), "marked after the drop");
    }

    #[test]
    fn a_panic_restores_the_mark() {
        let worker = MarkedWorker::new(Box::pin(async { panic!("transport panicked") }));
        assert!(catch_unwind(AssertUnwindSafe(|| worker.now_or_never())).is_err());
        assert!(!is_delivering());
    }
}
