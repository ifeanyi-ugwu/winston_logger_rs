use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use logform::LogInfo;

use super::report;

pub(crate) const HOLD_CAPACITY: usize = 1024;

/// Entries logged while the logger has no transport. The earliest
/// [`HOLD_CAPACITY`] are kept, so that startup entries survive.
///
/// The phase and the published routing change in a fixed order, so that an
/// entry is either held before the hold is emptied or sees the routing that has
/// transports: [`open`](Hold::open) comes before publishing a routing without
/// routes, [`release`](Hold::release) after publishing one with routes.
#[derive(Default)]
pub(crate) struct Hold(Mutex<HoldState>);

#[derive(Default)]
struct HoldState {
    entries: VecDeque<Arc<LogInfo>>,
    /// Entries refused since the hold was last emptied.
    dropped: u64,
    phase: Phase,
}

#[derive(Default)]
enum Phase {
    #[default]
    Holding,
    Routed,
    Closed,
}

impl Hold {
    /// `Err` returns the entry when a routing with transports is published.
    pub(super) fn push(&self, entry: Arc<LogInfo>) -> Result<(), Arc<LogInfo>> {
        let first;
        {
            let mut state = self.0.lock().unwrap();
            match state.phase {
                Phase::Routed => return Err(entry),
                Phase::Closed => return Ok(()),
                Phase::Holding => {}
            }
            first = state.entries.is_empty();
            if state.entries.len() < HOLD_CAPACITY {
                state.entries.push_back(entry);
            } else {
                state.dropped += 1;
            }
        }
        if first {
            report(format_args!(
                "[winston] no transport: holding up to {HOLD_CAPACITY} entries for the next one"
            ));
        }
        Ok(())
    }

    pub(crate) fn open(&self) {
        self.0.lock().unwrap().phase = Phase::Holding;
    }

    /// The held entries, for the routing just published.
    pub(crate) fn release(&self) -> Vec<Arc<LogInfo>> {
        let (held, dropped) = self.leave(Phase::Routed);
        if dropped > 0 {
            report(format_args!(
                "[winston] dropped {dropped} entries logged with no transport"
            ));
        }
        held
    }

    /// Discard what is held, and everything pushed from here on.
    pub(crate) fn close(&self) {
        let (held, dropped) = self.leave(Phase::Closed);
        let lost = held.len() as u64 + dropped;
        if lost > 0 {
            report(format_args!(
                "[winston] closed with no transport: {lost} entries lost"
            ));
        }
    }

    fn leave(&self, phase: Phase) -> (Vec<Arc<LogInfo>>, u64) {
        let mut state = self.0.lock().unwrap();
        state.phase = phase;
        (
            state.entries.drain(..).collect(),
            std::mem::take(&mut state.dropped),
        )
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.0.lock().unwrap().entries.len()
    }
}
