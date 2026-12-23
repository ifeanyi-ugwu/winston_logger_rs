//! `tracing-subscriber`'s JSON formatter, on the caller's thread and behind
//! `tracing-appender`.

use tracing_appender::non_blocking::{NonBlockingBuilder, WorkerGuard};
use tracing_subscriber::fmt::MakeWriter;

use super::{Adapter, Delivery, Encoder, Setup, Spec};
use crate::workload::Event;

fn install<W>(writer: W)
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    tracing_subscriber::fmt()
        .json()
        .flatten_event(true)
        .with_max_level(tracing::Level::INFO)
        .with_writer(writer)
        .init();
}

macro_rules! emit {
    ($level:ident, $event:expr) => {
        tracing::$level!(
            target: "logmark",
            seq = $event.seq,
            user = $event.user,
            path = $event.path,
            status = $event.status,
            elapsed_ms = $event.elapsed_ms,
            "{}",
            $event.message
        )
    };
}

pub struct TracingFmt;

impl Adapter for TracingFmt {
    const SPEC: Spec = Spec {
        name: "tracing",
        delivery: Delivery::Caller,
        encoder: Encoder::Native,
    };

    fn install(setup: Setup) -> Self {
        let output = setup.output;
        install(move || output.clone());
        Self
    }

    fn event(&self, event: &Event<'_>) {
        emit!(info, event);
    }

    fn disabled(&self, event: &Event<'_>) {
        emit!(debug, event);
    }

    // The global subscriber is never dropped, and holds nothing back.
    fn finish(self) {}
}

pub struct TracingAppender(WorkerGuard);

impl Adapter for TracingAppender {
    const SPEC: Spec = Spec {
        name: "tracing-appender",
        delivery: Delivery::Worker,
        encoder: Encoder::Native,
    };

    fn install(setup: Setup) -> Self {
        let (writer, guard) = NonBlockingBuilder::default()
            .buffered_lines_limit(setup.queue_capacity)
            .lossy(false)
            .finish(setup.output);
        install(writer);
        Self(guard)
    }

    fn event(&self, event: &Event<'_>) {
        emit!(info, event);
    }

    fn disabled(&self, event: &Event<'_>) {
        emit!(debug, event);
    }

    // The guard gives up after about a second, so a long backlog can outlive it.
    fn finish(self) {
        drop(self.0);
    }
}
