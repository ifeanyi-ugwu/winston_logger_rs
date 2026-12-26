use std::{
    thread,
    time::{Duration, Instant},
};

use futures::channel::oneshot;

use crate::{
    DynIngestHandle, DynQueryHandle, Ingestible, Medium, Queryable, Transport, TransportError,
    TransportResult,
};

/// Shortest pause between attempts, so a zero delay cannot spin the worker.
const MIN_DELAY: Duration = Duration::from_millis(1);

/// Longest [`retry_after`](TransportError::retry_after) that is honoured in full, so
/// that one bad value cannot stop a transport for good.
const MAX_HOLD: Duration = Duration::from_secs(60 * 60);

/// Retries a failed `log`, `log_batch` or `flush` with exponential backoff.
///
/// An outage starts at the first failure, and its retries share one window of
/// `limit`, however many calls fail during it. Once the window is spent, each
/// call makes at most one attempt and returns its
/// error, so a full queue behind a dead
/// endpoint drains at the cost of one attempt per call and `Logger::close` is
/// not held up for `limit` per entry.
///
/// Writes (`log` and `log_batch`) and flushes have separate outages, because
/// each can return `Ok` without reaching the endpoint: a write into a buffer, a
/// flush of an empty one. An outage ends, and the next failure gets a full
/// window, in one of two ways:
///
/// - A call of that kind succeeds. Any `Ok` from `flush` ends a flush outage,
///   since `Retry` cannot tell whether there was anything to flush.
/// - `Retry` is idle for longer than `limit` between the last transient failure
///   of that kind and the next call of that kind. Time inside any call does not
///   count as idle: not a call of the other kind, a refused one, or one that its
///   caller drops half-way. Time between calls does, including the time the
///   Logger's `on_error` hook takes on the worker. A queue that drains against a
///   dead endpoint therefore does not end the outage, unless the time between
///   calls adds up to more than `limit` before the next transient failure.
///
/// A transient error can ask for a delay with
/// [`retry_after`](TransportError::retry_after). `Retry` then pauses for that long,
/// or for its backoff if that is longer. A delay longer than what is left of the
/// window is not waited out: the call returns the error. Until the delay has passed,
/// later calls of the same kind do not reach the transport. Each waits out the rest
/// if it fits its window, and otherwise returns the same error. A call held back this
/// way counts as a transient failure, so it does not end the outage. An endpoint that
/// usually asks for more than `limit` therefore loses the entries written during the
/// delay, each reported as an error. A delay over one hour counts as one hour. The
/// attempt made by `close` is not held back.
///
/// A [permanent](crate::TransportError::permanent) error is never retried and
/// does not change the outage. A transport may raise one before any I/O, for an
/// entry it cannot serialize, so it says nothing about the endpoint.
///
/// `Logger::close` waits for the queue to drain. While no call succeeds, that
/// takes at most twice `limit`, one window for writes and one for flushes, plus
/// the time of one attempt per call and of the closing attempt, which is not
/// retried. Two things restore a window and can hold `close` for longer: a
/// success, from an endpoint that fails on and off, and time between calls that
/// adds up to more than `limit`, from a slow `on_error` hook.
///
/// `limit` bounds the pauses, not the attempts: a transport that can hang needs a
/// timeout of its own.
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
pub struct Retry<T> {
    inner: T,
    limit: Duration,
    initial_delay: Duration,
    max_delay: Duration,
    write_outage: Outage,
    flush_outage: Outage,
    /// When the last call ended.
    idle_since: Instant,
}

/// The retry state of one kind of call.
#[derive(Default)]
struct Outage {
    /// The current run of transient failures, if there is one.
    failures: Option<Failures>,
    /// Kept apart from `failures`: the destination's delay outlasts an outage
    /// that ends by idleness.
    hold: Option<Hold>,
}

struct Hold {
    until: Instant,
    error: TransportError,
}

struct Failures {
    first: Instant,
    /// Time since the last failure that no call of either kind was running.
    idle: Duration,
}

impl Outage {
    fn end(&mut self) {
        self.failures = None;
    }

    fn add_idle(&mut self, gap: Duration) {
        if let Some(failures) = &mut self.failures {
            failures.idle += gap;
        }
    }

    fn end_if_idle_beyond(&mut self, limit: Duration) {
        if self.failures.as_ref().is_some_and(|f| f.idle > limit) {
            self.end();
        }
    }

    /// Remember the delay a transient error asks for.
    fn hold(&mut self, error: &TransportError) {
        if let Some(delay) = error.retry_after() {
            self.hold = Some(Hold {
                until: now() + delay.min(MAX_HOLD),
                error: error.clone(),
            });
        }
    }

    /// The error to return without an attempt, while a delay is still running.
    fn held(&self) -> Option<TransportError> {
        let hold = self.hold.as_ref()?;
        let left = hold.until.saturating_duration_since(now());
        (!left.is_zero()).then(|| hold.error.clone().with_retry_after(left))
    }

    /// What is left of the window after a failure, or `None` once it is spent.
    fn remaining(&mut self, limit: Duration) -> Option<Duration> {
        let now = now();
        let failures = self.failures.get_or_insert(Failures {
            first: now,
            idle: Duration::ZERO,
        });
        failures.idle = Duration::ZERO;
        let remaining = limit.saturating_sub(now - failures.first);
        (!remaining.is_zero()).then_some(remaining)
    }
}

/// Notes the end of a call when it is dropped, so a call that its caller drops
/// half-way does not count as idle time.
struct Running<'a> {
    idle_since: &'a mut Instant,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        *self.idle_since = now();
    }
}

impl<T> Retry<T> {
    /// Retry for at most `limit` per outage. The delay starts at 50 ms and
    /// doubles per attempt up to 5 s. A delay the destination asks for can be longer.
    pub fn new(inner: T, limit: Duration) -> Self {
        Self {
            inner,
            limit,
            initial_delay: Duration::from_millis(50),
            max_delay: Duration::from_secs(5),
            write_outage: Outage::default(),
            flush_outage: Outage::default(),
            idle_since: now(),
        }
    }

    /// The pause after the first failure, at least 1 ms and at most the
    /// [maximum delay](Retry::max_delay).
    pub fn initial_delay(mut self, delay: Duration) -> Self {
        self.initial_delay = delay.max(MIN_DELAY);
        self
    }

    /// The longest backoff between two attempts, at least 1 ms. It does not shorten
    /// a delay the destination asks for.
    pub fn max_delay(mut self, delay: Duration) -> Self {
        self.max_delay = delay.max(MIN_DELAY);
        self
    }
}

fn now() -> Instant {
    #[cfg(test)]
    if let Some(now) = tests::virtual_now() {
        return now;
    }
    Instant::now()
}

/// Completes after `duration` on any executor. A helper thread keeps the time,
/// since the crate does not depend on an async runtime.
async fn sleep(duration: Duration) {
    #[cfg(test)]
    if tests::advance(duration) {
        return;
    }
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

/// Runs `$call` until it succeeds, fails for good or spends `$outage`'s window.
/// A macro because a closure cannot return a future that borrows the `&mut` it is
/// handed.
macro_rules! retrying {
    ($self:ident, $outage:ident, $call:expr) => {{
        let gap = now() - $self.idle_since;
        $self.write_outage.add_idle(gap);
        $self.flush_outage.add_idle(gap);
        $self.$outage.end_if_idle_beyond($self.limit);
        let _running = Running {
            idle_since: &mut $self.idle_since,
        };
        let mut delay = $self.initial_delay.min($self.max_delay);
        loop {
            let result = match $self.$outage.held() {
                Some(err) => Err(err),
                None => {
                    let result = $call.await;
                    if let Err(err) = &result {
                        if !err.is_permanent() {
                            $self.$outage.hold(err);
                        }
                    }
                    result
                }
            };
            match result {
                Ok(()) => {
                    $self.$outage.end();
                    break Ok(());
                }
                Err(err) if err.is_permanent() => break Err(err),
                Err(err) => {
                    let Some(remaining) = $self.$outage.remaining($self.limit) else {
                        break Err(err);
                    };
                    let asked = err.retry_after().unwrap_or_default().min(MAX_HOLD);
                    if asked > remaining {
                        break Err(err);
                    }
                    sleep(delay.min(remaining).max(asked)).await;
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
    use futures::{executor::block_on, FutureExt};
    use logform::{FormattedEntry, LogInfo};
    use std::{
        cell::Cell,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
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

    fn current_thread_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
    }

    fn entry(message: &str) -> FormattedEntry {
        FormattedEntry::new(LogInfo::new("info", message), None)
    }

    fn entries() -> Vec<FormattedEntry> {
        ["a", "b", "c"].map(entry).into()
    }

    thread_local! {
        static VIRTUAL_NOW: Cell<Option<Instant>> = const { Cell::new(None) };
    }

    /// The virtual time of this thread, if the test runs on one.
    pub(super) fn virtual_now() -> Option<Instant> {
        VIRTUAL_NOW.get()
    }

    /// Moves virtual time forward. `false` on a thread that uses real time.
    pub(super) fn advance(by: Duration) -> bool {
        VIRTUAL_NOW.set(VIRTUAL_NOW.get().map(|now| now + by));
        VIRTUAL_NOW.get().is_some()
    }

    /// Puts this thread on virtual time, where a pause takes none. Every test
    /// has a thread of its own.
    fn use_virtual_time() -> Instant {
        let start = Instant::now();
        VIRTUAL_NOW.set(Some(start));
        start
    }

    const LIMIT: Duration = Duration::from_millis(50);

    /// Down for good, with its window already used up by one failed write.
    fn spent() -> Retry<Flaky<false>> {
        use_virtual_time();
        let mut t = Retry::new(Flaky::failing(usize::MAX), LIMIT);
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

    const ATTEMPT: Duration = Duration::from_millis(1);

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
            advance(ATTEMPT);
            (!self.log_fails).then_some(()).ok_or("down".into())
        }

        async fn flush(&mut self) -> TransportResult<()> {
            self.flushes += 1;
            advance(ATTEMPT);
            (!self.flush_fails).then_some(()).ok_or("down".into())
        }
    }

    fn split(log_fails: bool, flush_fails: bool) -> Retry<Split> {
        use_virtual_time();
        let inner = Split {
            log_fails,
            flush_fails,
            logs: 0,
            flushes: 0,
        };
        Retry::new(inner, LIMIT)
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
    fn alternating_failures_spend_one_window_per_kind() {
        let mut t = split(true, true);
        let start = now();
        for _ in 0..5 {
            block_on(t.log(entry("x"))).unwrap_err();
            block_on(t.flush()).unwrap_err();
        }
        let attempts = (t.inner.logs + t.inner.flushes) as u32;
        let waited = now() - start - ATTEMPT * attempts;
        assert!(waited <= LIMIT * 2, "waited {waited:?}");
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

    /// Fails with these errors in order, then succeeds.
    struct Scripted(std::vec::IntoIter<TransportError>);

    impl Transport for Scripted {
        const MEDIUM: Medium = Medium::Remote;

        async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
            self.0.next().map_or(Ok(()), Err)
        }
    }

    fn down() -> TransportError {
        "down".into()
    }

    fn refused() -> TransportError {
        TransportError::permanent(std::io::Error::other("refused"))
    }

    #[test]
    fn refused_entries_do_not_reopen_the_window_of_a_dead_endpoint() {
        struct RefusesEverySecond(usize);
        impl Transport for RefusesEverySecond {
            const MEDIUM: Medium = Medium::Remote;

            async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
                self.0 += 1;
                Err(if entry.info.message == "refused" {
                    refused()
                } else {
                    down()
                })
            }
        }
        let start = use_virtual_time();
        let mut t = Retry::new(RefusesEverySecond(0), LIMIT);
        for message in ["x", "refused"].repeat(10) {
            block_on(t.log(entry(message))).unwrap_err();
        }
        assert_eq!(now() - start, LIMIT, "the drain waited beyond one window");
    }

    /// One transient failure, then a permanent one that ends the call. The
    /// outage it leaves behind has all but the first pause of its window left.
    fn refused_during_an_outage() -> Retry<Scripted> {
        use_virtual_time();
        let script = vec![down(), refused(), down()];
        let mut t =
            Retry::new(Scripted(script.into_iter()), LIMIT).initial_delay(Duration::from_millis(1));
        let err = block_on(t.log(entry("x"))).unwrap_err();
        assert!(err.is_permanent());
        t
    }

    #[test]
    fn an_idle_gap_longer_than_the_limit_ends_the_outage() {
        let mut t = refused_during_an_outage();
        advance(LIMIT * 2);
        block_on(t.log(entry("x"))).expect("the later failure has a window of its own");
    }

    /// Fails for good on `refused`, never answers `hang`, and is down for the
    /// rest. A `refused` or `hang` call runs for longer than the window.
    struct Slow(usize);

    impl Transport for Slow {
        const MEDIUM: Medium = Medium::Remote;

        async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
            self.0 += 1;
            match entry.info.message.as_str() {
                "refused" => {
                    advance(LIMIT * 2);
                    Err(refused())
                }
                "hang" => {
                    advance(LIMIT * 2);
                    std::future::pending().await
                }
                _ => Err(down()),
            }
        }
    }

    fn spent_and_slow() -> Retry<Slow> {
        use_virtual_time();
        let mut t = Retry::new(Slow(0), LIMIT);
        block_on(t.log(entry("x"))).unwrap_err();
        t.inner.0 = 0;
        t
    }

    #[test]
    fn a_slow_refusal_is_not_an_idle_gap() {
        let mut t = spent_and_slow();
        block_on(t.log(entry("refused"))).unwrap_err();
        block_on(t.log(entry("x"))).unwrap_err();
        assert_eq!(t.inner.0, 2);
    }

    #[test]
    fn short_pauses_between_calls_add_up_to_an_idle_gap() {
        for (pauses, reopened) in [(50, false), (51, true)] {
            use_virtual_time();
            let mut t = Retry::new(Flaky::<false>::failing(usize::MAX), LIMIT);
            block_on(t.log(entry("x"))).unwrap_err();

            t.inner.permanent = true;
            for _ in 0..pauses {
                block_on(t.log(entry("refused"))).unwrap_err();
                advance(LIMIT / 50);
            }
            t.inner.permanent = false;
            t.inner.attempts = 0;
            block_on(t.log(entry("x"))).unwrap_err();
            assert_eq!(t.inner.attempts > 1, reopened, "{pauses} pauses");
        }
    }

    #[test]
    fn a_dropped_call_is_not_an_idle_gap() {
        let mut t = spent_and_slow();
        assert!(t.log(entry("hang")).now_or_never().is_none());
        block_on(t.log(entry("x"))).unwrap_err();
        assert_eq!(t.inner.0, 2);
    }

    #[test]
    fn a_gap_after_a_slow_refusal_still_ends_the_outage() {
        let mut t = spent_and_slow();
        block_on(t.log(entry("refused"))).unwrap_err();
        advance(LIMIT * 2);
        block_on(t.log(entry("x"))).unwrap_err();
        assert!(t.inner.0 > 2, "{} attempts", t.inner.0);
    }

    #[test]
    fn a_permanent_error_leaves_a_spent_window_spent() {
        use_virtual_time();
        let mut script = vec![down(); 2];
        script.extend([refused(), down()]);
        // The first pause takes the whole window, so two failures spend it.
        let mut t = Retry::new(Scripted(script.into_iter()), LIMIT).initial_delay(LIMIT);
        for permanent in [false, true, false] {
            let err = block_on(t.log(entry("x"))).unwrap_err();
            assert_eq!(err.is_permanent(), permanent);
        }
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
        async fn write_while_another_task_runs() -> TransportResult<()> {
            let up = Arc::new(AtomicBool::new(false));
            let mut t = Retry::new(UpWhen(Arc::clone(&up)), Duration::from_secs(1))
                .initial_delay(Duration::from_millis(1));
            let other = async { up.store(true, Ordering::SeqCst) };
            futures::future::join(t.log(entry("x")), other).await.0
        }

        block_on(write_while_another_task_runs()).unwrap();
        current_thread_runtime()
            .block_on(write_while_another_task_runs())
            .unwrap();
    }

    /// Fails until `up_at`, asking for `asks` each time.
    struct Limited {
        asks: Duration,
        up_at: Instant,
        permanent: bool,
        attempts: Vec<Instant>,
    }

    impl Transport for Limited {
        const MEDIUM: Medium = Medium::Remote;

        async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
            let at = now();
            self.attempts.push(at);
            if at >= self.up_at {
                return Ok(());
            }
            let err = if self.permanent { refused() } else { down() };
            Err(err.with_retry_after(self.asks))
        }
    }

    const fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn limited(asks: Duration, up_after: Duration, limit: Duration) -> (Instant, Retry<Limited>) {
        let start = use_virtual_time();
        let inner = Limited {
            asks,
            up_at: start + up_after,
            permanent: false,
            attempts: Vec::new(),
        };
        (start, Retry::new(inner, limit))
    }

    #[test]
    fn an_asked_delay_is_waited_out_past_the_maximum_delay() {
        let (start, mut t) = limited(secs(7), secs(1), secs(30));
        block_on(t.log(entry("x"))).unwrap();
        assert_eq!(t.inner.attempts, [start, start + secs(7)]);
    }

    #[test]
    fn a_delay_as_long_as_the_window_gets_a_last_attempt() {
        let (start, mut t) = limited(secs(30), secs(30), secs(30));
        block_on(t.log(entry("x"))).unwrap();
        assert_eq!(t.inner.attempts, [start, start + secs(30)]);
    }

    #[test]
    fn calls_do_not_reach_the_transport_until_the_delay_has_passed() {
        let (start, mut t) = limited(secs(60), secs(1), secs(30));
        for _ in 0..100 {
            block_on(t.log(entry("x"))).unwrap_err();
        }
        assert_eq!(t.inner.attempts, [start]);
        assert_eq!(now(), start, "waited for a delay longer than the window");

        advance(secs(60));
        block_on(t.log(entry("x"))).unwrap();
    }

    #[test]
    fn a_held_call_waits_out_a_delay_that_fits_its_window() {
        let (start, mut t) = limited(secs(60), secs(1), secs(30));
        block_on(t.log(entry("x"))).unwrap_err();
        advance(secs(35));
        block_on(t.log(entry("x"))).unwrap();
        assert_eq!(t.inner.attempts, [start, start + secs(60)]);
    }

    #[test]
    fn a_delayed_write_does_not_hold_back_a_flush() {
        let (_, mut t) = limited(secs(60), secs(60), secs(30));
        block_on(t.log(entry("x"))).unwrap_err();
        block_on(t.flush()).unwrap();
    }

    #[test]
    fn an_absurd_delay_counts_as_an_hour() {
        let (start, mut t) = limited(Duration::MAX, secs(1), secs(30));
        block_on(t.log(entry("x"))).unwrap_err();
        advance(secs(3599));
        t.limit = Duration::ZERO;
        block_on(t.log(entry("x"))).unwrap_err();
        advance(secs(1));
        block_on(t.log(entry("x"))).unwrap();
        assert_eq!(t.inner.attempts, [start, start + secs(3600)]);
    }

    #[test]
    fn a_delay_on_a_permanent_error_holds_nothing_back() {
        let (_, mut t) = limited(secs(60), secs(60), secs(30));
        t.inner.permanent = true;
        for _ in 0..3 {
            block_on(t.log(entry("x"))).unwrap_err();
        }
        assert_eq!(t.inner.attempts.len(), 3);
    }

    #[test]
    fn a_dropped_wait_leaves_the_delay_running() {
        // In real time, since virtual time cannot drop a call half-way through a pause.
        let asks = Duration::from_millis(200);
        let start = Instant::now();
        let inner = Limited {
            asks,
            up_at: start + Duration::from_millis(1),
            permanent: false,
            attempts: Vec::new(),
        };
        let mut t = Retry::new(inner, secs(5));
        assert!(t.log(entry("x")).now_or_never().is_none());
        block_on(t.log(entry("x"))).unwrap();
        assert_eq!(t.inner.attempts.len(), 2);
        assert!(t.inner.attempts[1] - t.inner.attempts[0] >= asks);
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

    /// Random calls on a transport with random outcomes, checked against the
    /// rule stated over the recorded attempts instead of over running state.
    mod model {
        use super::*;

        const LIMIT: Duration = Duration::from_millis(40);
        const FIRST_DELAY: Duration = Duration::from_millis(3);
        const MAX_DELAY: Duration = Duration::from_millis(10);

        struct Rng(u64);

        impl Rng {
            /// SplitMix64.
            fn below(&mut self, n: u64) -> u64 {
                self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
                let mut z = self.0;
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                (z ^ (z >> 31)) % n
            }

            fn millis_below(&mut self, n: u64) -> Duration {
                Duration::from_millis(self.below(n))
            }
        }

        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Outcome {
            Delivered,
            Transient,
            Permanent,
        }

        #[derive(Clone, Copy, Debug)]
        struct Attempt {
            flush: bool,
            /// Equal for the attempts `Retry` made for one call.
            call: usize,
            started: Instant,
            ended: Instant,
            outcome: Outcome,
        }

        struct Random<const BATCHED: bool> {
            rng: Rng,
            flushes: usize,
            trace: Vec<Attempt>,
        }

        impl<const BATCHED: bool> Random<BATCHED> {
            fn attempt(&mut self, flush: bool, call: usize) -> TransportResult<()> {
                let started = now();
                // Mostly quick, at times longer than the window.
                let spread = if self.rng.below(10) == 0 { 60 } else { 3 };
                advance(self.rng.millis_below(spread));
                let (outcome, result) = match self.rng.below(10) {
                    0..=1 => (Outcome::Delivered, Ok(())),
                    2..=3 => (Outcome::Permanent, Err(refused())),
                    _ => (Outcome::Transient, Err(down())),
                };
                self.trace.push(Attempt {
                    flush,
                    call,
                    started,
                    ended: now(),
                    outcome,
                });
                result
            }
        }

        macro_rules! transport {
            ($batched:literal) => {
                impl Transport for Random<$batched> {
                    const MEDIUM: Medium = Medium::Remote;
                    const BATCHED: bool = $batched;

                    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
                        self.attempt(false, entry.info.message.parse().unwrap())
                    }

                    async fn log_batch(
                        &mut self,
                        entries: Vec<FormattedEntry>,
                    ) -> TransportResult<()> {
                        self.attempt(false, entries[0].info.message.parse().unwrap())
                    }

                    async fn flush(&mut self) -> TransportResult<()> {
                        self.attempt(true, self.flushes)
                    }
                }
            };
        }
        transport!(true);
        transport!(false);

        async fn run<const BATCHED: bool>(seed: u64) -> Vec<Attempt>
        where
            Random<BATCHED>: Transport,
        {
            use_virtual_time();
            let mut rng = Rng(seed);
            let transport = Random::<BATCHED> {
                rng: Rng(!seed),
                flushes: 0,
                trace: Vec::new(),
            };
            let mut t = Retry::new(transport, LIMIT)
                .initial_delay(FIRST_DELAY)
                .max_delay(MAX_DELAY);
            let mut entries = (0..).map(|id: usize| entry(&id.to_string()));
            for _ in 0..30 {
                let result = match rng.below(3) {
                    0 => t.log(entries.next().unwrap()).await,
                    1 => {
                        let len = 1 + rng.below(4) as usize;
                        t.log_batch(entries.by_ref().take(len).collect()).await
                    }
                    _ => {
                        t.inner.flushes += 1;
                        t.flush().await
                    }
                };
                let last = t.inner.trace.last().unwrap().outcome;
                assert_eq!(result.is_ok(), last == Outcome::Delivered);
                if rng.below(3) == 0 {
                    advance(rng.millis_below(100));
                }
            }
            t.inner.trace
        }

        /// The time between two instants that no call of either kind was running.
        fn idle(trace: &[Attempt], from: Instant, to: Instant) -> Duration {
            trace
                .windows(2)
                .filter(|w| (w[0].flush, w[0].call) != (w[1].flush, w[1].call))
                .filter(|w| w[0].ended >= from && w[1].started <= to)
                .map(|w| w[1].started - w[0].ended)
                .sum()
        }

        /// When the outage that `failed` belongs to began. `earlier` holds the
        /// attempts of the same kind before it, oldest first.
        fn outage_start(trace: &[Attempt], earlier: &[Attempt], failed: Attempt) -> Instant {
            let first_of_call = |a: Attempt| {
                let same_call = earlier.iter().find(|e| e.call == a.call);
                same_call.copied().unwrap_or(a)
            };
            let mut start = failed;
            for &previous in earlier.iter().rev() {
                match previous.outcome {
                    Outcome::Permanent => continue,
                    Outcome::Delivered => break,
                    Outcome::Transient => {
                        let resumed = first_of_call(start).started;
                        if idle(trace, previous.ended, resumed) > LIMIT {
                            break;
                        }
                        start = previous;
                    }
                }
            }
            start.ended
        }

        /// The pause the rule asks for after the last of `attempts`, or `None`
        /// if its call ends there.
        fn expected_pause(trace: &[Attempt], attempts: &[Attempt]) -> Option<Duration> {
            let (&last, earlier) = attempts.split_last().unwrap();
            if last.outcome != Outcome::Transient {
                return None;
            }
            let spent = last.ended - outage_start(trace, earlier, last);
            let left = LIMIT.checked_sub(spent).filter(|left| !left.is_zero())?;
            let repeats = earlier.iter().filter(|a| a.call == last.call).count();
            Some(
                (FIRST_DELAY * 2u32.pow(repeats as u32))
                    .min(MAX_DELAY)
                    .min(left),
            )
        }

        fn check(seed: u64, trace: &[Attempt]) {
            for flush in [false, true] {
                let attempts: Vec<_> = trace.iter().copied().filter(|a| a.flush == flush).collect();
                for i in 0..attempts.len() {
                    let next = attempts.get(i + 1).filter(|n| n.call == attempts[i].call);
                    assert_eq!(
                        next.map(|n| n.started - attempts[i].ended),
                        expected_pause(trace, &attempts[..=i]),
                        "seed {seed}, attempt {i}: {:#?}",
                        &attempts[i.saturating_sub(6)..=i],
                    );
                }
            }
        }

        #[test]
        fn random_sequences_follow_the_rule_on_both_executors() {
            let runtime = current_thread_runtime();
            for seed in 0..500 {
                check(seed, &block_on(run::<true>(seed)));
                check(seed, &block_on(run::<false>(seed)));
                check(seed, &runtime.block_on(run::<true>(seed)));
                check(seed, &runtime.block_on(run::<false>(seed)));
            }
        }
    }
}
