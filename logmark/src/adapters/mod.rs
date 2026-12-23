//! One adapter per logger under test.

mod log_facade;
mod slog_drains;
mod tracing_fmt;
mod winston_logger;

use crate::probe::ProbeWriter;
use crate::workload::Event;

pub use log_facade::{EnvLogger, Fern};
pub use slog_drains::{Slog, SlogAsync};
pub use tracing_fmt::{TracingAppender, TracingFmt};
pub use winston_logger::{Winston, WinstonDirect};

/// Where a record is written to its output.
#[derive(Clone, Copy)]
pub enum Delivery {
    /// On the thread that logged it.
    Caller,
    /// On a worker, behind a queue.
    Worker,
}

/// Who turns a record into JSON.
#[derive(Clone, Copy)]
pub enum Encoder {
    /// The logger's own JSON support.
    Native,
    /// The `serde_json` encoder in [`log_facade`], for loggers without one.
    Shared,
}

pub struct Spec {
    pub name: &'static str,
    pub delivery: Delivery,
    pub encoder: Encoder,
}

pub struct Setup {
    pub output: ProbeWriter,
    /// Records a [`Delivery::Worker`] logger may queue. A full queue blocks.
    pub queue_capacity: usize,
}

pub trait Adapter: Sized + Send + Sync + 'static {
    const SPEC: Spec;

    /// Called once per process, so it may install a global logger.
    fn install(setup: Setup) -> Self;

    /// Log `event` at info.
    fn event(&self, event: &Event<'_>);

    /// Log `event` at debug, which the installed level filters out.
    fn disabled(&self, event: &Event<'_>);

    /// Hand over everything accepted. The probe, not this return, shows when
    /// delivery is complete.
    fn finish(self);
}

/// Declares the registry, so a name exists in exactly one place: the adapter.
macro_rules! registry {
    ($($ty:ident),+) => {
        /// Every name [`with_adapter`] accepts.
        pub const NAMES: &[&str] = &[$(<$ty as Adapter>::SPEC.name),+];

        /// Binds `$adapter` to the type named `$name` and evaluates `$body`,
        /// keeping the timed path free of dynamic dispatch.
        macro_rules! with_adapter {
            ($name:expr, $adapter:ident => $body:expr) => {{
                use $crate::adapters::*;
                let name: &str = $name;
                $(if name == <$ty as Adapter>::SPEC.name {
                    type $adapter = $ty;
                    Some($body)
                } else)+ {
                    None
                }
            }};
        }
        pub(crate) use with_adapter;
    };
}

registry!(
    EnvLogger,
    Fern,
    Slog,
    SlogAsync,
    TracingFmt,
    TracingAppender,
    Winston,
    WinstonDirect
);
