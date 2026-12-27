use std::{future::Future, panic::AssertUnwindSafe, pin::Pin, sync::Arc};

use futures::channel::mpsc as fmpsc;
use futures::{FutureExt, StreamExt};

/// A runtime-agnostic task spawner: a closure that hands each future to an
/// executor, which has to run it to completion. For a Tokio `Handle` that is
/// `Arc::new(move |fut| { handle.spawn(fut); })`. Where dropping the returned
/// task cancels it, as with `smol::spawn`, detach the task:
/// `Arc::new(|fut| smol::spawn(fut).detach())`.
pub type SpawnFn = Arc<dyn Fn(Pin<Box<dyn Future<Output = ()> + Send + 'static>>) + Send + Sync>;

/// The built-in spawner: runs each future on its own OS thread. Used
/// automatically when no spawner is provided.
///
/// Simple and isolating — a transport that blocks in `poll` can't stall any
/// other. But each transport runs on its own worker thread, so a logger
/// with many transports spawns many OS threads and oversubscribes the scheduler,
/// and fan-out cost then grows faster than the transport count. For many
/// transports, prefer [`pooled_spawner`] (bounded threads, tolerates blocking) or
/// [`single_threaded_spawner`] (fastest, non-blocking sinks only).
pub fn default_spawner() -> SpawnFn {
    Arc::new(|fut: Pin<Box<dyn Future<Output = ()> + Send + 'static>>| {
        std::thread::spawn(move || {
            futures::executor::block_on(fut);
        });
    })
}

pub(super) type SpawnedFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// Spawn one OS thread running a cooperative executor (a `FuturesUnordered`
/// pumped by an mpsc channel) and return the sender that feeds futures to it.
/// Shared by [`single_threaded_spawner`] and [`pooled_spawner`].
fn spawn_cooperative_executor(name: String) -> fmpsc::UnboundedSender<SpawnedFuture> {
    let (tx, rx) = fmpsc::unbounded::<SpawnedFuture>();
    std::thread::Builder::new()
        .name(name)
        .spawn(move || {
            futures::executor::block_on(async move {
                let mut rx = rx;
                let mut tasks = futures::stream::FuturesUnordered::new();
                loop {
                    futures::select! {
                        incoming = rx.next() => match incoming {
                            // An unwind out of one future would end the thread
                            // and every other worker on it.
                            Some(fut) => tasks.push(AssertUnwindSafe(fut).catch_unwind()),
                            None => break,
                        },
                        _ = tasks.select_next_some() => {},
                    }
                }
                while tasks.next().await.is_some() {}
            });
        })
        .expect("failed to spawn winston executor thread");
    tx
}

/// Single-threaded spawner: every spawned future runs on one shared OS thread,
/// multiplexed cooperatively via a `FuturesUnordered` set.
///
/// The fastest option for fully async / non-blocking transports: no thread
/// per transport. But every worker shares the one thread, so a
/// transport that performs synchronous blocking I/O inside `poll` stalls every
/// other task — pick [`default_spawner`] or [`pooled_spawner`] in that case.
/// A panic in one transport ends that transport only.
pub fn single_threaded_spawner() -> SpawnFn {
    let tx = spawn_cooperative_executor("winston-executor".into());
    Arc::new(move |fut| {
        let _ = tx.unbounded_send(fut);
    })
}

/// Bounded-pool spawner: `n` cooperative executor threads, with spawned futures
/// distributed round-robin.
///
/// Caps total threads at `n` regardless of transport count, so it does **not**
/// oversubscribe the scheduler the way [`default_spawner`] does at many
/// transports — while a transport that blocks in `poll` stalls only the tasks
/// sharing its worker, not all of them (unlike [`single_threaded_spawner`]). The
/// scalable middle ground: prefer it for loggers with many transports,
/// especially a mix of blocking and non-blocking sinks. A panic in one transport
/// ends that transport only.
///
/// `n` is clamped to at least 1; a good value is roughly the core count.
pub fn pooled_spawner(n: usize) -> SpawnFn {
    let n = n.max(1);
    let senders: Vec<_> = (0..n)
        .map(|i| spawn_cooperative_executor(format!("winston-executor-{i}")))
        .collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    Arc::new(move |fut| {
        let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % n;
        let _ = senders[idx].unbounded_send(fut);
    })
}
