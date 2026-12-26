#![allow(dead_code)]

use std::{
    sync::{mpsc, Arc, Mutex},
    thread,
    time::Duration,
};

use logform::{FormattedEntry, LogInfo, Meta};
use tracing::{field::Field, span, Event, Subscriber};
use tracing_subscriber::{layer::Context, Layer};
use winston::{Medium, Transport, TransportResult};

/// Transport that keeps every entry. Clones share the store.
#[derive(Clone, Default)]
pub struct Capture(Arc<Mutex<Vec<LogInfo>>>);

impl Capture {
    pub fn entries(&self) -> Vec<LogInfo> {
        self.0.lock().unwrap().clone()
    }

    pub fn messages(&self) -> Vec<String> {
        self.entries().into_iter().map(|e| e.message).collect()
    }

    /// The metadata of the only entry.
    pub fn meta(&self) -> Meta {
        let mut entries = self.entries();
        assert_eq!(entries.len(), 1, "expected one entry, got {entries:?}");
        entries.remove(0).meta
    }
}

impl Transport for Capture {
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        self.0.lock().unwrap().push(entry.info);
        Ok(())
    }
}

/// A layer from another crate: records what it is shown and filters nothing.
#[derive(Clone, Default)]
pub struct Recorder(Arc<Mutex<Vec<String>>>);

impl Recorder {
    pub fn seen(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

struct Message(String);

impl tracing::field::Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<S: Subscriber> Layer<S> for Recorder {
    fn on_new_span(&self, attrs: &span::Attributes<'_>, _: &span::Id, _: Context<'_, S>) {
        let name = attrs.metadata().name();
        self.0.lock().unwrap().push(format!("span {name}"));
    }

    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut message = Message(String::new());
        event.record(&mut message);
        self.0.lock().unwrap().push(message.0);
    }
}

/// Runs `f` on its own thread and fails if it does not finish.
pub fn finishes(what: &str, f: impl FnOnce() + Send + 'static) {
    let (done, finished) = mpsc::channel();
    thread::spawn(move || {
        f();
        let _ = done.send(());
    });
    assert!(
        finished.recv_timeout(Duration::from_secs(60)).is_ok(),
        "{what} did not finish"
    );
}
