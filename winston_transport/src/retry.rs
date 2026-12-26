use std::{
    thread,
    time::{Duration, Instant},
};

use futures::channel::oneshot;

use crate::{
    DynIngestHandle, DynQueryHandle, Ingestible, Medium, Queryable, Transport, TransportResult,
};

/// Shortest pause between attempts, so a zero delay cannot spin the worker.
const MIN_DELAY: Duration = Duration::from_millis(1);

/// Retries a failed `log`, `log_batch` or `flush` with exponential backoff.
///
/// An outage starts at the first failure, and its retries share one window of
/// `limit`, however many calls fail during it. Once the window is spent, each
/// call makes one attempt and returns its error, so a full queue behind a dead
/// endpoint drains at the cost of one attempt per call and `Logger::close` is
/// not held up for `limit` per entry.
///
/// A success ends the outage, and the next failure gets a full window. A
/// [permanent](crate::TransportError::permanent) error is returned at once and also ends
/// it, because an endpoint that rejects an entry is reachable.
///
/// Writes (`log` and `log_batch`) and flushes have separate outages, because
/// each can return `Ok` without reaching the endpoint: a write into a buffer, a
/// flush of an empty one. When both fail, each spends its own window.
///
/// `limit` bounds the waiting, not the attempts: a transport that can hang needs
/// a timeout of its own.
///
/// A retry repeats the same call with the same input, which is safe for a
/// transport that keeps the [error contract](Transport#errors). When the
/// destination accepted a write and only its acknowledgement was lost, the
/// retry writes the entry twice, unless the destination deduplicates.
///
/// The wait does not block the executor. It does hold the transport's worker, so
/// the queue behind a failing write backs up during it. Pair `Retry` with a
/// [`Medium::Remote`] transport, whose queue drops the newest entry when full.
/// On a blocking queue the producer waits for the whole window.
///
/// `close` is not retried.
pub struct Retry<T> {
    inner: T,
    limit: Duration,
    initial_delay: Duration,
    max_delay: Duration,
    write_outage: Outage,
    flush_outage: Outage,
}

/// When the current run of failures began, if there is one.
#[derive(Default)]
struct Outage(Option<Instant>);

impl Outage {
    fn end(&mut self) {
        self.0 = None;
    }

    /// What is left of the window after a failure, or `None` once it is spent.
    fn remaining(&mut self, limit: Duration) -> Option<Duration> {
        let now = Instant::now();
        let since = *self.0.get_or_insert(now);
        let remaining = limit.saturating_sub(now - since);
        (!remaining.is_zero()).then_some(remaining)
    }
}

impl<T> Retry<T> {
    /// Retry for at most `limit` per outage. The delay starts at 50 ms and
    /// doubles per attempt up to 5 s.
    pub fn new(inner: T, limit: Duration) -> Self {
        Self {
            inner,
            limit,
            initial_delay: Duration::from_millis(50),
            max_delay: Duration::from_secs(5),
            write_outage: Outage::default(),
            flush_outage: Outage::default(),
        }
    }

    /// The pause after the first failure, at least 1 ms and at most the
    /// [maximum delay](Retry::max_delay).
    pub fn initial_delay(mut self, delay: Duration) -> Self {
        self.initial_delay = delay.max(MIN_DELAY);
        self
    }

    /// The longest pause between two attempts, at least 1 ms.
    pub fn max_delay(mut self, delay: Duration) -> Self {
        self.max_delay = delay.max(MIN_DELAY);
        self
    }
}

/// Completes after `duration` on any executor. A helper thread keeps the time,
/// since the crate does not depend on an async runtime.
async fn sleep(duration: Duration) {
    let (wake, woken) = oneshot::channel::<()>();
    let timer = thread::Builder::new()
        .name("winston-retry-timer".into())
        .spawn(move || {
            thread::sleep(duration);
            let _ = wake.send(());
        });
    match timer {
        Ok(_) => {
            let _ = woken.await;
        }
        // Without a timer thread the choice is to block or to spin.
        Err(_) => thread::sleep(duration),
    }
}

/// Runs `$call` until it succeeds, fails for good or spends `$outage`'s window. A macro because a
/// closure cannot return a future that borrows the `&mut` it is handed.
macro_rules! retrying {
    ($self:ident, $outage:ident, $call:expr) => {{
        let mut delay = $self.initial_delay.min($self.max_delay);
        loop {
            match $call.await {
                Ok(()) => {
                    $self.$outage.end();
                    break Ok(());
                }
                Err(err) if err.is_permanent() => {
                    $self.$outage.end();
                    break Err(err);
                }
                Err(err) => {
                    let Some(remaining) = $self.$outage.remaining($self.limit) else {
                        break Err(err);
                    };
                    sleep(delay.min(remaining)).await;
                    delay = delay.saturating_mul(2).min($self.max_delay);
                }
            }
        }
    }};
}

impl<E, T> Transport<E> for Retry<T>
where
    E: Clone + Send + 'static,
    T: Transport<E>,
{
    const MEDIUM: Medium = T::MEDIUM;
    const BATCHED: bool = T::BATCHED;

    async fn log(&mut self, entry: E) -> TransportResult<()> {
        retrying!(self, write_outage, self.inner.log(entry.clone()))
    }

    async fn log_batch(&mut self, entries: Vec<E>) -> TransportResult<()> {
        if T::BATCHED {
            return retrying!(self, write_outage, self.inner.log_batch(entries.clone()));
        }
        // The default `log_batch` leaves the entries before a failure delivered,
        // so repeating the batch would write them again.
        for entry in entries {
            self.log(entry).await?;
        }
        Ok(())
    }

    async fn flush(&mut self) -> TransportResult<()> {
        retrying!(self, flush_outage, self.inner.flush())
    }

    async fn close(self) -> TransportResult<()> {
        self.inner.close().await
    }
}

impl<T: Queryable> Queryable for Retry<T> {
    fn query_handle(&self) -> Box<dyn DynQueryHandle> {
        self.inner.query_handle()
    }
}

impl<T: Ingestible> Ingestible for Retry<T> {
    fn ingest_handle(&self) -> Box<dyn DynIngestHandle> {
        self.inner.ingest_handle()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TransportError;
    use futures::executor::block_on;
    use logform::{FormattedEntry, LogInfo};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    /// Fails while `failures_left` is above zero. Every attempt is counted and
    /// a successful one records what it delivered.
    #[derive(Default)]
    struct Flaky<const BATCHED: bool> {
        failures_left: usize,
        permanent: bool,
        attempts: usize,
        delivered: Vec<String>,
    }

    impl<const BATCHED: bool> Flaky<BATCHED> {
        fn failing(failures_left: usize) -> Self {
            Self {
                failures_left,
                ..Self::default()
            }
        }

        fn attempt(&mut self, entries: Vec<FormattedEntry>) -> TransportResult<()> {
            self.attempts += 1;
            if self.failures_left > 0 {
                self.failures_left -= 1;
                let down = std::io::Error::other("down");
                return Err(if self.permanent {
                    TransportError::permanent(down)
                } else {
                    TransportError::other(down)
                });
            }
            self.delivered
                .extend(entries.into_iter().map(|e| e.info.message));
            Ok(())
        }
    }

    impl Transport for Flaky<false> {
        const MEDIUM: Medium = Medium::Remote;

        async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
            self.attempt(vec![entry])
        }
    }

    impl Transport for Flaky<true> {
        const MEDIUM: Medium = Medium::Remote;
        const BATCHED: bool = true;

        async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
            self.attempt(vec![entry])
        }

        async fn log_batch(&mut self, entries: Vec<FormattedEntry>) -> TransportResult<()> {
            self.attempt(entries)
        }
    }

    fn entry(message: &str) -> FormattedEntry {
        FormattedEntry::new(LogInfo::new("info", message), None)
    }

    fn entries() -> Vec<FormattedEntry> {
        ["a", "b", "c"].map(entry).into()
    }

    /// Down for good, with its window already used up by one failed write.
    fn spent() -> Retry<Flaky<false>> {
        let mut t = Retry::new(Flaky::failing(usize::MAX), Duration::from_millis(20))
            .initial_delay(Duration::from_millis(5));
        block_on(t.log(entry("x"))).unwrap_err();
        assert!(t.inner.attempts >= 2, "the first failure was not retried");
        t.inner.attempts = 0;
        t
    }

    #[test]
    fn retries_until_the_write_succeeds() {
        let mut t = Retry::new(Flaky::<false>::failing(2), Duration::from_secs(5))
            .initial_delay(Duration::from_millis(1));
        block_on(t.log(entry("x"))).unwrap();
        assert_eq!(t.inner.attempts, 3);
    }

    #[test]
    fn gives_up_after_the_limit_with_the_last_error() {
        let mut t = Retry::new(
            Flaky::<false>::failing(usize::MAX),
            Duration::from_millis(30),
        )
        .initial_delay(Duration::from_millis(5));
        let err = block_on(t.log(entry("x"))).unwrap_err();
        assert_eq!(err.to_string(), "down");
        assert!(t.inner.attempts >= 2);
    }

    #[test]
    fn calls_after_the_window_is_spent_make_one_attempt_each() {
        let mut t = spent();
        for _ in 0..20 {
            block_on(t.log(entry("x"))).unwrap_err();
        }
        assert_eq!(t.inner.attempts, 20);
    }

    #[test]
    fn a_successful_write_restores_the_window() {
        let mut t = spent();
        t.limit = Duration::from_secs(5);
        *t.write_outage.0.as_mut().unwrap() -= t.limit;
        t.inner.failures_left = 0;
        block_on(t.log(entry("x"))).unwrap();

        t.inner.failures_left = 1;
        block_on(t.log(entry("x"))).unwrap();
        assert_eq!(t.inner.attempts, 3);
    }

    #[test]
    fn a_flush_with_nothing_to_do_does_not_restore_the_window() {
        let mut t = spent();
        block_on(t.flush()).unwrap();
        block_on(t.log(entry("x"))).unwrap_err();
        assert_eq!(t.inner.attempts, 1);
    }

    /// Writes and flushes fail independently of each other.
    struct Split {
        log_fails: bool,
        flush_fails: bool,
        logs: usize,
        flushes: usize,
    }

    impl Transport for Split {
        const MEDIUM: Medium = Medium::Remote;

        async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
            self.logs += 1;
            (!self.log_fails).then_some(()).ok_or("down".into())
        }

        async fn flush(&mut self) -> TransportResult<()> {
            self.flushes += 1;
            (!self.flush_fails).then_some(()).ok_or("down".into())
        }
    }

    fn split(log_fails: bool, flush_fails: bool) -> Retry<Split> {
        let inner = Split {
            log_fails,
            flush_fails,
            logs: 0,
            flushes: 0,
        };
        Retry::new(inner, Duration::from_millis(100)).initial_delay(Duration::from_millis(20))
    }

    #[test]
    fn a_buffered_write_does_not_restore_the_window_of_a_failing_flush() {
        let mut t = split(false, true);
        let mut flushes_per_round = Vec::new();
        for _ in 0..3 {
            t.inner.flushes = 0;
            block_on(t.log(entry("x"))).unwrap();
            block_on(t.flush()).unwrap_err();
            flushes_per_round.push(t.inner.flushes);
        }
        assert!(flushes_per_round[0] >= 2, "{flushes_per_round:?}");
        assert_eq!(flushes_per_round[1..], [1, 1]);
    }

    #[test]
    fn an_empty_flush_after_a_failed_one_does_not_restore_the_window_of_failing_writes() {
        let mut t = split(true, true);
        block_on(t.flush()).unwrap_err();
        block_on(t.log(entry("x"))).unwrap_err();

        t.inner.flush_fails = false;
        block_on(t.flush()).unwrap();
        t.inner.logs = 0;
        block_on(t.log(entry("x"))).unwrap_err();
        assert_eq!(t.inner.logs, 1);
    }

    #[test]
    fn a_permanent_error_ends_the_outage() {
        /// Gives the outcomes in order, then succeeds.
        struct Scripted(std::vec::IntoIter<TransportError>);
        impl Transport for Scripted {
            const MEDIUM: Medium = Medium::Remote;

            async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
                self.0.next().map_or(Ok(()), Err)
            }
        }
        let limit = Duration::from_millis(50);
        let rejected = TransportError::permanent(std::io::Error::other("rejected"));
        let script = vec!["down".into(), rejected, "down".into()];
        let mut t =
            Retry::new(Scripted(script.into_iter()), limit).initial_delay(Duration::from_millis(1));

        let err = block_on(t.log(entry("x"))).unwrap_err();
        assert!(err.is_permanent());
        thread::sleep(limit * 2);

        block_on(t.log(entry("x"))).expect("the later failure has a window of its own");
    }

    #[test]
    fn a_permanent_error_is_not_retried() {
        let mut t = Retry::new(
            Flaky::<false> {
                failures_left: 1,
                permanent: true,
                ..Flaky::default()
            },
            Duration::from_secs(5),
        );
        let err = block_on(t.log(entry("x"))).unwrap_err();
        assert!(err.is_permanent());
        assert_eq!(t.inner.attempts, 1);
    }

    #[test]
    fn a_retried_batch_is_delivered_once_and_in_order() {
        let mut t = Retry::new(Flaky::<true>::failing(2), Duration::from_secs(5))
            .initial_delay(Duration::from_millis(1));
        block_on(t.log_batch(entries())).unwrap();
        assert_eq!(t.inner.attempts, 3);
        assert_eq!(t.inner.delivered, ["a", "b", "c"]);
    }

    #[test]
    fn a_transport_without_a_bulk_path_repeats_only_the_failed_entry() {
        struct FailsOnB(Flaky<false>);
        impl Transport for FailsOnB {
            const MEDIUM: Medium = Medium::Remote;

            async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
                if entry.info.message == "b" && self.0.attempts == 1 {
                    self.0.failures_left = 1;
                }
                self.0.attempt(vec![entry])
            }
        }
        let mut t = Retry::new(FailsOnB(Flaky::default()), Duration::from_secs(5))
            .initial_delay(Duration::from_millis(1));
        block_on(t.log_batch(entries())).unwrap();
        assert_eq!(t.inner.0.attempts, 4, "one of the writes was not retried");
        assert_eq!(t.inner.0.delivered, ["a", "b", "c"]);
    }

    /// The write succeeds only once the other future has run, on the one thread
    /// both share. A wait that blocks the thread never lets it.
    #[test]
    fn waiting_lets_other_tasks_on_the_same_thread_run() {
        struct UpWhen(Arc<AtomicBool>);
        impl Transport for UpWhen {
            const MEDIUM: Medium = Medium::Remote;

            async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
                if self.0.load(Ordering::SeqCst) {
                    Ok(())
                } else {
                    Err("down".into())
                }
            }
        }
        let up = Arc::new(AtomicBool::new(false));
        let mut t = Retry::new(UpWhen(Arc::clone(&up)), Duration::from_secs(1))
            .initial_delay(Duration::from_millis(1));

        let (written, ()) = block_on(futures::future::join(t.log(entry("x")), async {
            up.store(true, Ordering::SeqCst)
        }));

        written.unwrap();
    }

    #[test]
    fn a_zero_initial_delay_does_not_spin() {
        let mut t = Retry::new(
            Flaky::<false>::failing(usize::MAX),
            Duration::from_millis(20),
        )
        .initial_delay(Duration::ZERO);
        block_on(t.log(entry("x"))).unwrap_err();
        assert!(t.inner.attempts <= 21, "{} attempts", t.inner.attempts);
    }

    #[test]
    fn the_delay_never_exceeds_the_maximum() {
        // Uncapped, the first pause uses up the whole window and the second
        // failure is final.
        let mut t = Retry::new(Flaky::<false>::failing(2), Duration::from_secs(2))
            .initial_delay(Duration::from_secs(3600))
            .max_delay(Duration::from_millis(1));
        block_on(t.log(entry("x"))).unwrap();
    }
}
