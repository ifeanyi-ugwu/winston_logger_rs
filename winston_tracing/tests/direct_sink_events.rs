//! A logger used directly, beside a global subscriber that feeds it, whose
//! console writer emits events.

mod common;

use std::{io, sync::Arc};

use common::{finishes, Recorder};
use logform::LogInfo;
use tracing_subscriber::prelude::*;
use winston::{Logger, LoggerTransport, WriteSink};
use winston_tracing::prelude::*;

struct NoisyWriter;

impl io::Write for NoisyWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        tracing::info!("from the writer");
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        tracing::info!("from the writer's flush");
        Ok(())
    }
}

#[test]
fn a_writers_events_do_not_come_back_through_the_layer() {
    let neighbour = Recorder::default();
    let logger = Arc::new(Logger::builder().build());
    let handle = logger
        .add_transport(LoggerTransport::from_sink(WriteSink::new(NoisyWriter)))
        .unwrap();
    tracing_subscriber::registry()
        .with(Arc::clone(&logger).layer())
        .with(neighbour.clone())
        .init();

    let used = Arc::clone(&logger);
    finishes("log or flush", move || {
        used.log(LogInfo::new("info", "written directly"));
        used.flush().unwrap();
    });

    let seen = neighbour.seen();
    assert!(seen.iter().any(|s| s == "from the writer"), "{seen:?}");
    assert!(
        seen.iter().any(|s| s == "from the writer's flush"),
        "{seen:?}"
    );
    // An event that came back would be offered to the locked sink and refused.
    let stats = logger.transport_stats(handle).unwrap();
    assert_eq!((stats.dispatched_total, stats.failed_total), (1, 0));
}
