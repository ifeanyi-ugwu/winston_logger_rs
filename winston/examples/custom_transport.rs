//! A custom transport, with a per-transport level and an error hook.
//!
//! Run: `cargo run -p winston --example custom_transport`

use std::sync::{Arc, Mutex};

use winston::{
    format::{FormattedEntry, LogInfo},
    log, Logger, LoggerTransport, Medium, Transport, TransportResult,
};

/// Collects rendered lines in memory.
#[derive(Clone, Default)]
struct Memory(Arc<Mutex<Vec<String>>>);

impl Transport for Memory {
    // Local transports block the caller when their queue is full. A network
    // transport would use `Medium::Remote`, which drops the newest entry.
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        self.0.lock().unwrap().push(entry.to_string());
        Ok(())
    }
}

fn main() {
    let memory = Memory::default();
    let logger = Logger::builder()
        .transport(
            LoggerTransport::new(memory.clone())
                .with_level("warn")
                .on_error(|op, err| eprintln!("memory transport {op:?} failed: {err}")),
        )
        .build();

    logger.log(LogInfo::new("info", "below the transport's level"));
    log!(logger, error, "reaches the transport", code = 7);
    logger.flush().unwrap();

    for line in memory.0.lock().unwrap().iter() {
        println!("{line}");
    }
}
