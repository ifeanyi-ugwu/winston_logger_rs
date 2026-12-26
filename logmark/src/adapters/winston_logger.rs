//! winston with `timestamp` and `json`, behind a queue and on the caller's
//! thread.

use winston::format::{json, timestamp, FinalizeExt as _};
use winston::{transports::WriterTransport, Logger, LoggerTransport, WriteSink};

use super::{Adapter, Delivery, Encoder, Setup, Spec};
use crate::workload::Event;

fn logger(transport: LoggerTransport) -> Logger {
    // The default timestamp has millisecond precision; the verifier requires microseconds.
    let stamp = timestamp()
        .with_format("%Y-%m-%dT%H:%M:%S%.6fZ")
        .expect("a valid timestamp pattern");
    Logger::builder()
        .level("info")
        .format(stamp.finalize(json()))
        .transport(transport)
        .build()
}

macro_rules! emit {
    ($level:ident, $logger:expr, $event:expr) => {
        winston::log!(
            $logger,
            $level,
            $event.message,
            seq = $event.seq,
            user = $event.user,
            path = $event.path,
            status = $event.status,
            elapsed_ms = $event.elapsed_ms
        )
    };
}

pub struct Winston(Logger);

impl Adapter for Winston {
    const SPEC: Spec = Spec {
        name: "winston",
        delivery: Delivery::Worker,
        encoder: Encoder::Native,
    };

    fn install(setup: Setup) -> Self {
        let transport = LoggerTransport::new(WriterTransport::new(setup.output))
            .with_queue_capacity(setup.queue_capacity);
        Self(logger(transport))
    }

    fn event(&self, event: &Event<'_>) {
        emit!(info, self.0, event);
    }

    fn disabled(&self, event: &Event<'_>) {
        emit!(debug, self.0, event);
    }

    fn finish(self) {
        self.0.close();
    }
}

pub struct WinstonDirect(Logger);

impl Adapter for WinstonDirect {
    const SPEC: Spec = Spec {
        name: "winston-direct",
        delivery: Delivery::Caller,
        encoder: Encoder::Native,
    };

    fn install(setup: Setup) -> Self {
        let transport = LoggerTransport::from_sink(WriteSink::new(setup.output));
        Self(logger(transport))
    }

    fn event(&self, event: &Event<'_>) {
        emit!(info, self.0, event);
    }

    fn disabled(&self, event: &Event<'_>) {
        emit!(debug, self.0, event);
    }

    fn finish(self) {
        self.0.close();
    }
}
