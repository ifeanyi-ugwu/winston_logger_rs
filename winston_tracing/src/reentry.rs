//! Keeps the layers from logging events that their own output path emits.

use std::{
    cell::Cell,
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use futures::future::BoxFuture;
use winston::SpawnFn;

thread_local! {
    /// One flag for every layer in the process: two layers whose transports
    /// both emit events would otherwise log each other's forever.
    static MUTED: Cell<bool> = const { Cell::new(false) };
}

/// Mutes the current thread until dropped.
pub(crate) struct Muted {
    outer: bool,
}

/// Mute the current thread, whether or not it already is.
pub(crate) fn mute() -> Muted {
    Muted {
        outer: MUTED.replace(true),
    }
}

/// Mute the current thread, or return `None` when the call comes from inside
/// output that is already muted.
pub(crate) fn enter() -> Option<Muted> {
    let muted = mute();
    (!muted.outer).then_some(muted)
}

impl Drop for Muted {
    fn drop(&mut self) {
        MUTED.set(self.outer);
    }
}

/// A future whose polls, and drop, run muted.
pub(crate) struct MutedTask<'a>(Option<BoxFuture<'a, ()>>);

impl<'a> MutedTask<'a> {
    pub(crate) fn new(task: BoxFuture<'a, ()>) -> Self {
        Self(Some(task))
    }
}

impl Future for MutedTask<'_> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let _muted = mute();
        match &mut self.0 {
            Some(task) => task.as_mut().poll(cx),
            None => Poll::Ready(()),
        }
    }
}

impl Drop for MutedTask<'_> {
    fn drop(&mut self) {
        let _muted = mute();
        self.0 = None;
    }
}

/// Wrap a spawner so that the layers of this crate ignore tracing events
/// emitted by the tasks it runs. Other layers still see those events.
///
/// A transport can emit events while it writes; HTTP clients do. Logged by the
/// layer that feeds the transport, each write produces the next one. When the
/// transport's queue is full and its policy is `Block`, the worker waits for
/// room that only it can make.
///
/// [`DirectLayer`](crate::DirectLayer) wraps the spawner it is given. A
/// [`Logger`](winston::Logger) starts its workers before a layer sees it, so
/// pass the wrapped spawner to its builder. Do the same for a
/// [`Queued`](winston::Queued) built by hand.
///
/// ```rust,no_run
/// use tracing_subscriber::prelude::*;
/// use winston::{default_spawner, Logger};
/// use winston_tracing::{muted_spawner, prelude::*};
///
/// let logger = Logger::builder()
///     .spawner(muted_spawner(default_spawner()))
///     .transport(winston::transports::stdout())
///     .build();
/// tracing_subscriber::registry().with(logger.layer()).init();
/// ```
///
/// This covers code that runs on the worker. Work a transport hands to another
/// thread or task, such as an HTTP client's connection task, is not covered.
/// Exclude it by target:
///
/// ```rust
/// use tracing_subscriber::{filter::filter_fn, prelude::*};
/// use winston::default_spawner;
/// use winston_tracing::DirectLayer;
///
/// let layer = DirectLayer::builder(default_spawner()).build();
/// let subscriber = tracing_subscriber::registry()
///     .with(layer.with_filter(filter_fn(|meta| !meta.target().starts_with("hyper"))));
/// ```
pub fn muted_spawner(spawn_fn: SpawnFn) -> SpawnFn {
    Arc::new(move |task| spawn_fn(Box::pin(MutedTask::new(task))))
}
