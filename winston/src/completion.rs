//! A one-time event that any number of callers can wait for.
//!
//! `futures`' `Shared` does not fit: a waiter dropped while it polls, as one
//! that only looks or that times out, can take a wake meant for the others.

use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, Waker},
};

use parking_lot::Mutex;

#[derive(Default)]
struct State {
    done: bool,
    next_id: u64,
    /// The latest waker of every waiter that has been polled and not dropped.
    wakers: HashMap<u64, Waker>,
}

/// Completes the event when dropped, so an abandoned or panicking task
/// completes it too.
pub(crate) struct Reporter(Arc<Mutex<State>>);

/// The waiting side. Clones wait for the same event.
#[derive(Clone)]
pub(crate) struct Completion(Arc<Mutex<State>>);

pub(crate) fn channel() -> (Reporter, Completion) {
    let state = Arc::new(Mutex::new(State::default()));
    (Reporter(Arc::clone(&state)), Completion(state))
}

impl Drop for Reporter {
    fn drop(&mut self) {
        let wakers = {
            let mut state = self.0.lock();
            state.done = true;
            std::mem::take(&mut state.wakers)
        };
        // Outside the lock: a waker can run its task at once.
        for waker in wakers.into_values() {
            waker.wake();
        }
    }
}

impl Completion {
    pub(crate) fn is_done(&self) -> bool {
        self.0.lock().done
    }

    pub(crate) fn wait(&self) -> Wait {
        Wait {
            state: Arc::clone(&self.0),
            id: None,
        }
    }
}

pub(crate) struct Wait {
    state: Arc<Mutex<State>>,
    /// Assigned by the first poll that has to wait.
    id: Option<u64>,
}

impl Future for Wait {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let waker = cx.waker().clone();
        let this = &mut *self;
        let mut state = this.state.lock();
        if state.done {
            return Poll::Ready(());
        }
        let id = *this.id.get_or_insert_with(|| {
            state.next_id += 1;
            state.next_id
        });
        let replaced = state.wakers.insert(id, waker);
        drop(state);
        drop(replaced);
        Poll::Pending
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            let waker = self.state.lock().wakers.remove(&id);
            drop(waker);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::task::{waker, ArcWake};
    use futures::FutureExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Wakes(AtomicUsize);
    impl ArcWake for Wakes {
        fn wake_by_ref(this: &Arc<Self>) {
            this.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn poll(wait: &mut Wait, wakes: &Arc<Wakes>) -> Poll<()> {
        wait.poll_unpin(&mut Context::from_waker(&waker(Arc::clone(wakes))))
    }

    #[test]
    fn every_waiter_is_woken_whoever_polled_or_gave_up_after_it() {
        let (reporter, completion) = channel();
        let (first, second, gone) = <(Arc<Wakes>, Arc<Wakes>, Arc<Wakes>)>::default();
        let (mut a, mut b) = (completion.wait(), completion.wait());
        assert!(poll(&mut a, &first).is_pending());
        assert!(poll(&mut b, &second).is_pending());
        let mut dropped = completion.wait();
        assert!(poll(&mut dropped, &gone).is_pending());
        drop(dropped);
        assert!(!completion.is_done());

        drop(reporter);

        let wakes = [&first, &second, &gone].map(|w| w.0.load(Ordering::SeqCst));
        assert_eq!(wakes, [1, 1, 0]);
        assert!(completion.is_done());
        assert!(poll(&mut a, &first).is_ready() && poll(&mut b, &second).is_ready());
    }

    #[test]
    fn a_waiter_that_moves_to_another_task_is_woken_there() {
        let (reporter, completion) = channel();
        let (before, after) = <(Arc<Wakes>, Arc<Wakes>)>::default();
        let mut wait = completion.wait();
        assert!(poll(&mut wait, &before).is_pending());
        assert!(poll(&mut wait, &after).is_pending());
        drop(reporter);
        let wakes = [&before, &after].map(|w| w.0.load(Ordering::SeqCst));
        assert_eq!(wakes, [0, 1]);
    }
}
