//! Events emitted from inside a layer callback. `tracing` itself stops these
//! while any scoped subscriber exists, so this binary only installs a global
//! one.

mod common;

use std::{
    fmt, io,
    sync::{mpsc, Arc, Mutex, OnceLock},
    thread,
    time::Duration,
};

use common::{Capture, Recorder};
use futures::future::BoxFuture;
use logform::{FinalizeExt, Format, FormattedEntry, LogInfo};
use tracing_subscriber::prelude::*;
use winston::{default_spawner, Logger, Offer, Sink, WriteSink};
use winston_tracing::{prelude::*, DirectLayer};

struct NoisyFormat;

impl Format<LogInfo> for NoisyFormat {
    type Out = LogInfo;

    fn transform(&self, info: LogInfo) -> Option<LogInfo> {
        tracing::info!("from the format");
        Some(info)
    }
}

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

/// A sink that is not one of winston's, so only this crate knows that its
/// events come from the output path.
#[derive(Default)]
struct NoisySink(Mutex<()>);

impl Sink<FormattedEntry> for NoisySink {
    fn offer(&self, _: FormattedEntry) -> Offer {
        let _writing = self.0.lock().unwrap();
        tracing::info!("from the sink");
        Offer::Accepted
    }

    fn flush(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            let _writing = self.0.lock().unwrap();
            tracing::info!("from the sink's flush");
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        self.flush()
    }
}

struct NoisyDebug;

impl fmt::Debug for NoisyDebug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        tracing::info!("from the value");
        f.write_str("formatted")
    }
}

struct Installed {
    direct: DirectLayer,
    logger: Arc<Logger>,
    direct_entries: Capture,
    logger_entries: Capture,
    neighbour: Recorder,
}

fn installed() -> &'static Installed {
    static INSTALLED: OnceLock<Installed> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        let (direct_entries, logger_entries) = (Capture::default(), Capture::default());
        let neighbour = Recorder::default();
        let direct = DirectLayer::builder(default_spawner())
            .format(NoisyFormat.into_pipeline())
            .sink(WriteSink::new(NoisyWriter))
            .sink(NoisySink::default())
            .transport(direct_entries.clone())
            .build();
        let logger = Arc::new(
            Logger::builder()
                .format(NoisyFormat.into_pipeline())
                .transport(logger_entries.clone())
                .build(),
        );
        tracing_subscriber::registry()
            .with(direct.clone())
            .with(Arc::clone(&logger).layer())
            .with(neighbour.clone())
            .init();
        Installed {
            direct,
            logger,
            direct_entries,
            logger_entries,
            neighbour,
        }
    })
}

/// Runs `f` on its own thread and fails if it does not finish.
fn finishes(what: &str, f: impl FnOnce() + Send + 'static) {
    let (done, finished) = mpsc::channel();
    thread::spawn(move || {
        f();
        let _ = done.send(());
    });
    assert!(
        finished.recv_timeout(Duration::from_secs(5)).is_ok(),
        "{what} did not finish"
    );
}

/// One test, because the subscriber and its captures are process-wide.
#[test]
fn events_from_formats_writers_and_values_do_not_reenter_the_layers() {
    let installed = installed();

    finishes("an event through a noisy format, writer and sink", || {
        tracing::info!("request");
    });
    finishes("a flush of a noisy writer and sink", || {
        installed.direct.flush()
    });
    finishes("recording a noisy value", || {
        let span = tracing::info_span!("job", status = tracing::field::Empty);
        let _entered = span.enter();
        span.record("status", tracing::field::debug(NoisyDebug));
        tracing::info!("job done");
    });
    installed.direct.flush();
    installed.logger.flush().unwrap();

    for capture in [&installed.direct_entries, &installed.logger_entries] {
        let entries = capture.entries();
        let of_interest: Vec<_> = entries
            .iter()
            .filter(|e| e.message != "from the value")
            .collect();
        assert_eq!(of_interest.len(), 2, "got {entries:?}");
        assert_eq!(of_interest[0].message, "request");
        assert_eq!(of_interest[1].message, "job done");
        assert_eq!(of_interest[1].meta["status"], "formatted");
    }
    let seen = installed.neighbour.seen();
    for message in [
        "from the format",
        "from the writer",
        "from the sink",
        "from the sink's flush",
        "from the value",
    ] {
        assert!(seen.iter().any(|s| s == message), "{message}: {seen:?}");
    }
}
