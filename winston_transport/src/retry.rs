use std::{
    thread,
    time::{Duration, Instant},
};

use crate::{
    DynIngestHandle, DynQueryHandle, Ingestible, Medium, Queryable, Transport, TransportResult,
};

/// Retries a failed `log` or `flush` with exponential backoff until it succeeds
/// or `limit` has elapsed, then returns the last error.
///
/// Retries run on the transport's worker and sleep its thread, so the queue
/// behind a failing write backs up for up to `limit`. Pair it with a
/// [`Medium::Remote`] transport, whose queue drops the newest entry when full.
/// On a blocking queue the producer waits for the whole retry window.
/// `close` is not retried.
pub struct Retry<T> {
    inner: T,
    limit: Duration,
    initial_delay: Duration,
}

impl<T> Retry<T> {
    /// Retry for at most `limit`, starting at a 50 ms delay that doubles per attempt.
    pub fn new(inner: T, limit: Duration) -> Self {
        Self {
            inner,
            limit,
            initial_delay: Duration::from_millis(50),
        }
    }

    pub fn initial_delay(mut self, delay: Duration) -> Self {
        self.initial_delay = delay;
        self
    }
}

/// Runs `$call` until it succeeds or the retry window closes. A macro because a
/// closure cannot return a future that borrows the `&mut` it is handed.
macro_rules! retrying {
    ($self:ident, $call:expr) => {{
        let started = Instant::now();
        let mut delay = $self.initial_delay;
        loop {
            match $call.await {
                Ok(()) => break Ok(()),
                Err(err) => {
                    let remaining = $self.limit.saturating_sub(started.elapsed());
                    if remaining.is_zero() {
                        break Err(err);
                    }
                    thread::sleep(delay.min(remaining));
                    delay = delay.saturating_mul(2);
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
        retrying!(self, self.inner.log(entry.clone()))
    }

    async fn log_batch(&mut self, entries: Vec<E>) -> TransportResult<()> {
        retrying!(self, self.inner.log_batch(entries.clone()))
    }

    async fn flush(&mut self) -> TransportResult<()> {
        retrying!(self, self.inner.flush())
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
    use logform::{FormattedEntry, LogInfo};

    struct FailsFirst {
        failures_left: usize,
        calls: usize,
    }

    impl Transport for FailsFirst {
        const MEDIUM: Medium = Medium::Remote;

        async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
            self.calls += 1;
            if self.failures_left > 0 {
                self.failures_left -= 1;
                return Err("down".into());
            }
            Ok(())
        }
    }

    fn entry() -> FormattedEntry {
        FormattedEntry::new(LogInfo::new("info", "x"), None)
    }

    #[test]
    fn retries_until_the_write_succeeds() {
        let mut t = Retry::new(
            FailsFirst {
                failures_left: 2,
                calls: 0,
            },
            Duration::from_secs(5),
        )
        .initial_delay(Duration::from_millis(1));
        futures::executor::block_on(t.log(entry())).unwrap();
        assert_eq!(t.inner.calls, 3);
    }

    #[test]
    fn gives_up_after_the_limit_with_the_last_error() {
        let mut t = Retry::new(
            FailsFirst {
                failures_left: usize::MAX,
                calls: 0,
            },
            Duration::from_millis(30),
        )
        .initial_delay(Duration::from_millis(5));
        let err = futures::executor::block_on(t.log(entry())).unwrap_err();
        assert_eq!(err.to_string(), "down");
        assert!(t.inner.calls >= 2);
    }
}
