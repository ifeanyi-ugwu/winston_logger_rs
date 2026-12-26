mod common;

use logform::{FormattedEntry, LogInfo};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;
use winston::Logger;
use winston_transport::{Medium, Transport, TransportResult};

/// Closes the global logger while it writes its first entry.
struct Closing {
    ended: Option<mpsc::Sender<()>>,
    go: mpsc::Receiver<()>,
    written: Arc<Mutex<usize>>,
}

impl Transport for Closing {
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
        if let Some(ended) = self.ended.take() {
            self.go.recv().unwrap();
            winston::close();
            ended.send(()).unwrap();
        }
        std::thread::sleep(Duration::from_millis(5));
        *self.written.lock().unwrap() += 1;
        Ok(())
    }
}

#[test]
fn the_guard_waits_for_a_close_started_by_a_worker() {
    common::finishes(|| {
        let (ended_tx, ended) = mpsc::channel();
        let (release, go) = mpsc::channel();
        let written = Arc::new(Mutex::new(0));
        let guard = winston::init_guarded(
            Logger::builder()
                .transport(Closing {
                    ended: Some(ended_tx),
                    go,
                    written: Arc::clone(&written),
                })
                .build(),
        );
        for _ in 0..11 {
            winston::log(LogInfo::new("info", "x"));
        }
        release.send(()).unwrap();
        ended.recv().unwrap();

        drop(guard);
        assert_eq!(*written.lock().unwrap(), 11);
    });
}
