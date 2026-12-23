//! slog with `slog-json`, on the caller's thread and behind `slog-async`.

use std::sync::Mutex;

use slog::{o, Drain, Logger};

use super::{Adapter, Delivery, Encoder, Setup, Spec};
use crate::probe::ProbeWriter;
use crate::workload::Event;

fn json(output: ProbeWriter) -> slog_json::Json<ProbeWriter> {
    slog_json::Json::new(output).add_default_keys().build()
}

macro_rules! emit {
    ($level:ident, $logger:expr, $event:expr) => {
        slog::$level!($logger, "{}", $event.message;
            "seq" => $event.seq,
            "user" => $event.user,
            "path" => $event.path,
            "status" => $event.status,
            "elapsed_ms" => $event.elapsed_ms)
    };
}

pub struct Slog(Logger);

impl Adapter for Slog {
    const SPEC: Spec = Spec {
        name: "slog",
        delivery: Delivery::Caller,
        encoder: Encoder::Native,
    };

    fn install(setup: Setup) -> Self {
        // Without a runtime filter a debug build writes debug records.
        let drain = Mutex::new(json(setup.output))
            .filter_level(slog::Level::Info)
            .fuse();
        Self(Logger::root(drain, o!()))
    }

    fn event(&self, event: &Event<'_>) {
        emit!(info, self.0, event);
    }

    fn disabled(&self, event: &Event<'_>) {
        emit!(debug, self.0, event);
    }

    fn finish(self) {}
}

pub struct SlogAsync(Logger);

impl Adapter for SlogAsync {
    const SPEC: Spec = Spec {
        name: "slog-async",
        delivery: Delivery::Worker,
        encoder: Encoder::Native,
    };

    fn install(setup: Setup) -> Self {
        let drain = slog_async::Async::new(json(setup.output).fuse())
            .chan_size(setup.queue_capacity)
            .overflow_strategy(slog_async::OverflowStrategy::Block)
            .build()
            .filter_level(slog::Level::Info)
            .fuse();
        Self(Logger::root(drain, o!()))
    }

    fn event(&self, event: &Event<'_>) {
        emit!(info, self.0, event);
    }

    fn disabled(&self, event: &Event<'_>) {
        emit!(debug, self.0, event);
    }

    // Dropping the last handle drains the queue and joins the worker.
    fn finish(self) {}
}
