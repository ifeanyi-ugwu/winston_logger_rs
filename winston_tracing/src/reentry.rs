//! Keeps the layers from logging events that their own output path emits.

use std::{
    cell::Cell,
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use futures::future::BoxFuture;
use winston::is_delivering;

thread_local! {
    /// Set while a layer runs formats and sinks. [`is_delivering`] covers
    /// winston's workers and writers, but not a format or a sink written
    /// outside winston. One flag serves every layer in the process: two layers
    /// whose sinks both emit events would otherwise log each other's forever.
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

/// Whether the current thread is running an output path.
pub(crate) fn in_output() -> bool {
    is_delivering() || MUTED.get()
}

/// Mute the current thread, or return `None` when the call comes from inside
/// an output path.
pub(crate) fn enter() -> Option<Muted> {
    (!in_output()).then(mute)
}

impl Drop for Muted {
    fn drop(&mut self) {
        MUTED.set(self.outer);
    }
}

/// A flush or close of the sinks whose polls run muted.
pub(crate) struct MutedTask<'a>(pub(crate) BoxFuture<'a, ()>);

impl Future for MutedTask<'_> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let _muted = mute();
        self.0.as_mut().poll(cx)
    }
}
