//! `Retry` in real time: recorded attempts are replayed against a simulation of
//! the outage rule that shares no code with it.

use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use logform::{FormattedEntry, LogInfo};
use winston_transport::{Medium, Retry, Transport, TransportError, TransportResult};

const FIRST_DELAY: f64 = 3.0;
const MAX_DELAY: f64 = 8.0;

/// How close to the limit either outcome is accepted, in milliseconds. `Retry`
/// reads the clock a moment after the transport does.
const TOLERANCE: f64 = 2.0;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Outcome {
    Delivered,
    Transient,
    Permanent,
}

/// One attempt, timed in milliseconds.
#[derive(Clone, Copy, Debug)]
struct Attempt {
    flush: bool,
    call: usize,
    started: f64,
    ended: f64,
    outcome: Outcome,
}

struct Rng(u64);

impl Rng {
    /// Xorshift.
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % n
    }
}

struct Random<const BATCHED: bool> {
    rng: Rng,
    epoch: Instant,
    flushes: Arc<AtomicUsize>,
    trace: Arc<Mutex<Vec<Attempt>>>,
    percent_delivered: u64,
    percent_permanent: u64,
}

impl<const BATCHED: bool> Random<BATCHED> {
    fn clock(&self) -> f64 {
        self.epoch.elapsed().as_secs_f64() * 1e3
    }

    fn attempt(&mut self, flush: bool, call: usize) -> TransportResult<()> {
        let started = self.clock();
        let duration = match self.rng.below(12) {
            0 => 30,
            1..=3 => self.rng.below(8),
            _ => 0,
        };
        if duration > 0 {
            thread::sleep(Duration::from_millis(duration));
        }
        let roll = self.rng.below(100);
        let (outcome, result) = if roll < self.percent_delivered {
            (Outcome::Delivered, Ok(()))
        } else if roll < self.percent_delivered + self.percent_permanent {
            (Outcome::Permanent, Err(refused()))
        } else {
            (Outcome::Transient, Err("down".into()))
        };
        self.trace.lock().unwrap().push(Attempt {
            flush,
            call,
            started,
            ended: self.clock(),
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

            async fn log_batch(&mut self, entries: Vec<FormattedEntry>) -> TransportResult<()> {
                self.attempt(false, entries[0].info.message.parse().unwrap())
            }

            async fn flush(&mut self) -> TransportResult<()> {
                self.attempt(true, self.flushes.load(Ordering::Relaxed))
            }
        }
    };
}
transport!(true);
transport!(false);

fn refused() -> TransportError {
    TransportError::permanent(std::io::Error::other("refused"))
}

fn entry(message: impl Into<String>) -> FormattedEntry {
    FormattedEntry::new(LogInfo::new("info", message), None)
}

fn current_thread_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
}

async fn record<const BATCHED: bool>(seed: u64, limit: u64) -> Vec<Attempt>
where
    Random<BATCHED>: Transport,
{
    let (percent_delivered, percent_permanent) =
        [(10, 10), (3, 40), (25, 25), (0, 0), (5, 70)][(seed % 5) as usize];
    let trace = Arc::new(Mutex::new(Vec::new()));
    let flushes = Arc::new(AtomicUsize::new(0));
    let transport = Random::<BATCHED> {
        rng: Rng(seed * 104_729 + 3),
        epoch: Instant::now(),
        flushes: Arc::clone(&flushes),
        trace: Arc::clone(&trace),
        percent_delivered,
        percent_permanent,
    };
    let mut retry = Retry::new(transport, Duration::from_millis(limit))
        .initial_delay(Duration::from_secs_f64(FIRST_DELAY / 1e3))
        .max_delay(Duration::from_secs_f64(MAX_DELAY / 1e3));
    let mut rng = Rng(seed * 7919 + 17);
    let mut entries = (0..).map(|id: usize| entry(id.to_string()));
    for _ in 0..18 {
        let _ = match rng.below(3) {
            0 => retry.log(entries.next().unwrap()).await,
            1 => {
                let len = 1 + rng.below(3) as usize;
                retry.log_batch(entries.by_ref().take(len).collect()).await
            }
            _ => {
                flushes.fetch_add(1, Ordering::Relaxed);
                retry.flush().await
            }
        };
        if rng.below(3) == 0 {
            thread::sleep(Duration::from_millis(rng.below(50)));
        }
    }
    let trace = trace.lock().unwrap();
    trace.clone()
}

#[derive(Clone, Copy)]
struct Outage {
    began: f64,
    /// Time outside any call since the last transient failure of this kind.
    idle: f64,
}

/// Replays `trace` and returns the index of the first attempt that the rule does
/// not allow. Each kind of call has a set of possible states, which holds both
/// outcomes of a decision that was too close to call.
fn replay(trace: &[Attempt], limit: f64) -> Result<(), usize> {
    let mut states: [Vec<Option<Outage>>; 2] = [vec![None], vec![None]];
    let mut previous: Option<Attempt> = None;
    let mut delay = FIRST_DELAY;
    for (i, &attempt) in trace.iter().enumerate() {
        let kind = usize::from(attempt.flush);
        let same_call = |a: &Attempt| a.flush == attempt.flush && a.call == attempt.call;
        if !previous.as_ref().is_some_and(same_call) {
            delay = FIRST_DELAY;
            let gap = previous.map_or(0.0, |p| attempt.started - p.ended);
            for outage in states.iter_mut().flatten().flatten() {
                outage.idle += gap;
            }
            states[kind] = states[kind]
                .iter()
                .flat_map(|state| match state {
                    Some(o) if o.idle > limit + TOLERANCE => vec![None],
                    Some(o) if o.idle > limit - TOLERANCE => vec![None, *state],
                    _ => vec![*state],
                })
                .collect();
        }
        let next = trace.get(i + 1).filter(|a| same_call(a));
        match attempt.outcome {
            Outcome::Delivered | Outcome::Permanent if next.is_some() => return Err(i),
            Outcome::Delivered => states[kind] = vec![None],
            Outcome::Permanent => {}
            Outcome::Transient => {
                states[kind] = states[kind]
                    .iter()
                    .map(|state| state.map_or(attempt.ended, |o| o.began))
                    .filter(|began| {
                        let left = limit - (attempt.ended - began);
                        match next {
                            Some(next) => {
                                let pause = next.started - attempt.ended;
                                left > -TOLERANCE && pause >= delay.min(left) - TOLERANCE
                            }
                            None => left < TOLERANCE,
                        }
                    })
                    .map(|began| Some(Outage { began, idle: 0.0 }))
                    .collect();
                if states[kind].is_empty() {
                    return Err(i);
                }
                delay = (delay * 2.0).min(MAX_DELAY);
            }
        }
        previous = Some(attempt);
    }
    Ok(())
}

/// Runs one seed. A stalled thread can push a decision past the tolerance, so a
/// seed fails only when three runs in a row do.
fn check(seed: u64) -> Result<(), String> {
    let limit = 20 + seed % 21;
    let runtime = current_thread_runtime();
    let mut failure = String::new();
    for _ in 0..3 {
        let trace = if seed.is_multiple_of(2) {
            runtime.block_on(record::<true>(seed, limit))
        } else {
            runtime.block_on(record::<false>(seed, limit))
        };
        match replay(&trace, limit as f64) {
            Ok(()) => return Ok(()),
            Err(i) => {
                let around = &trace[i.saturating_sub(5)..trace.len().min(i + 2)];
                failure = format!("seed {seed}, limit {limit}, attempt {i}: {around:#?}");
            }
        }
    }
    Err(failure)
}

#[test]
fn recorded_attempts_follow_the_outage_rule() {
    const THREADS: u64 = 50;
    let workers: Vec<_> = (0..THREADS)
        .map(|worker| {
            thread::spawn(move || {
                (worker..500)
                    .step_by(THREADS as usize)
                    .filter_map(|seed| check(seed).err())
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let failures: Vec<_> = workers
        .into_iter()
        .flat_map(|worker| worker.join().unwrap())
        .collect();
    assert!(
        failures.is_empty(),
        "{} seeds failed, first: {}",
        failures.len(),
        failures[0]
    );
}

/// The refusals take longer than the limit together, with no pause between them.
#[test]
fn slow_refusals_do_not_reopen_the_window_of_a_dead_endpoint() {
    struct Dead(Arc<AtomicUsize>);

    impl Transport for Dead {
        const MEDIUM: Medium = Medium::Remote;

        async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
            if entry.info.message == "refused" {
                thread::sleep(Duration::from_millis(5));
                return Err(refused());
            }
            self.0.fetch_add(1, Ordering::Relaxed);
            Err("down".into())
        }
    }

    let attempts = Arc::new(AtomicUsize::new(0));
    let mut retry = Retry::new(Dead(Arc::clone(&attempts)), Duration::from_millis(30))
        .initial_delay(Duration::from_millis(3));
    let per_round = current_thread_runtime().block_on(async {
        let mut per_round = Vec::new();
        for _ in 0..5 {
            retry.log(entry("x")).await.unwrap_err();
            per_round.push(attempts.swap(0, Ordering::Relaxed));
            for _ in 0..8 {
                retry.log(entry("refused")).await.unwrap_err();
            }
        }
        per_round
    });
    assert!(per_round[0] >= 2, "{per_round:?}");
    assert_eq!(per_round[1..], [1, 1, 1, 1]);
}

/// The call, start, end and delay asked for of an attempt. `None` is a success.
type Asked = (usize, Duration, Duration, Option<Duration>);

/// Random delays, some longer than the window.
struct Asking {
    rng: Rng,
    epoch: Instant,
    trace: Arc<Mutex<Vec<Asked>>>,
}

impl Transport for Asking {
    const MEDIUM: Medium = Medium::Remote;

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        let started = self.epoch.elapsed();
        let asked = match self.rng.below(4) {
            0 => None,
            1 => Some(Duration::from_millis(100 + self.rng.below(100))),
            _ => Some(Duration::from_millis(1 + self.rng.below(8))),
        };
        let call = entry.info.message.parse().unwrap();
        self.trace
            .lock()
            .unwrap()
            .push((call, started, self.epoch.elapsed(), asked));
        match asked {
            None => Ok(()),
            Some(delay) => Err(TransportError::from("busy").with_retry_after(delay)),
        }
    }
}

#[test]
fn no_attempt_is_made_before_the_delay_asked_for() {
    const WINDOW: Duration = Duration::from_millis(60);
    let trace = Arc::new(Mutex::new(Vec::new()));
    let transport = Asking {
        rng: Rng(104_729),
        epoch: Instant::now(),
        trace: Arc::clone(&trace),
    };
    let mut retry = Retry::new(transport, WINDOW).initial_delay(Duration::from_millis(1));
    current_thread_runtime().block_on(async {
        for call in 0..300 {
            let _ = retry.log(entry(call.to_string())).await;
            if call % 7 == 0 {
                thread::sleep(Duration::from_millis(70));
            }
        }
    });
    let trace = trace.lock().unwrap();
    let mut waited_out = 0;
    for pair in trace.windows(2) {
        let [(call, _, ended, asked), (next_call, started, ..)] = [pair[0], pair[1]];
        if let Some(delay) = asked {
            assert!(started >= ended + delay, "{pair:?}");
            waited_out += usize::from(call == next_call);
        }
    }
    assert!(waited_out > 50, "gave up on delays that fit: {waited_out}");
}
