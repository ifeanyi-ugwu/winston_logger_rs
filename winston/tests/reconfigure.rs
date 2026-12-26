//! `configure` changes what the options set and keeps the rest.

mod common;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use common::MockTransport;
use logform::{FormattedEntry, LogInfo, Meta};
use winston::{Logger, LoggerOptions, LoggerTransport, Medium, Transport, TransportResult};

/// Keeps the rendered text of each entry.
#[derive(Clone, Default)]
struct Rendered(Arc<Mutex<Vec<String>>>);

impl Transport for Rendered {
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        self.0
            .lock()
            .unwrap()
            .push(entry.rendered.unwrap_or_default());
        Ok(())
    }
}

fn entry(level: &str) -> LogInfo {
    LogInfo::new(level, "message")
}

fn held_entry_survives(change: LoggerOptions) {
    let logger = Logger::new(None);
    logger.log(entry("info"));
    logger.configure(change);

    let transport = MockTransport::new();
    logger.add_transport(transport.clone());
    logger.flush().unwrap();

    assert_eq!(transport.log_count(), 1);
}

#[test]
fn a_change_without_transports_keeps_held_entries() {
    held_entry_survives(LoggerOptions::new());
    held_entry_survives(LoggerOptions::new().level("debug"));
    held_entry_survives(LoggerOptions::new().transports(Vec::<LoggerTransport>::new()));
}

#[test]
fn held_entries_go_to_a_transport_given_to_configure() {
    let logger = Logger::new(None);
    logger.log(entry("info"));

    let transport = MockTransport::new();
    logger.configure(LoggerOptions::new().transport(transport.clone()));
    logger.flush().unwrap();

    assert_eq!(transport.log_count(), 1);
}

#[test]
fn a_level_change_keeps_the_transports() {
    let transport = MockTransport::new();
    let logger = Logger::builder().transport(transport.clone()).build();

    logger.configure(LoggerOptions::new().level("debug"));
    logger.log(entry("debug"));
    logger.flush().unwrap();

    assert_eq!(transport.log_count(), 1);
}

#[test]
fn new_transports_replace_the_old_and_keep_the_level() {
    let old = MockTransport::new();
    let new = MockTransport::new();
    let logger = Logger::builder()
        .level("error")
        .transport(old.clone())
        .build();

    logger.configure(LoggerOptions::new().transport(new.clone()));
    logger.log(entry("info"));
    logger.log(entry("error"));
    logger.flush().unwrap();

    assert_eq!(old.log_count(), 0);
    assert_eq!(new.log_count(), 1);
}

#[test]
fn configure_on_a_child_changes_the_parent_and_keeps_the_bindings() {
    let transport = MockTransport::new();
    let parent = Logger::builder().build();
    let mut bindings = Meta::new();
    bindings.insert("request", "42".into());
    let child = parent.child(bindings);

    child.configure(LoggerOptions::new().transport(transport.clone()));
    parent.log(entry("info"));
    child.log(entry("info"));
    parent.flush().unwrap();

    let logs = transport.logs.lock().unwrap();
    assert_eq!(logs.len(), 2);
    assert!(logs[0].meta.get("request").is_none());
    assert!(logs[1].meta.get("request").is_some());
}

#[test]
fn a_level_change_keeps_the_format() {
    let transport = Rendered::default();
    let logger = Logger::builder()
        .format(logform::printf(|info| format!("custom {}", info.message)))
        .transport(transport.clone())
        .build();

    logger.configure(LoggerOptions::new().level("debug"));
    logger.log(entry("info"));
    logger.flush().unwrap();

    assert_eq!(*transport.0.lock().unwrap(), ["custom message"]);
}

#[test]
fn a_level_change_keeps_the_level_table() {
    let transport = MockTransport::new();
    let logger = Logger::builder()
        .levels(HashMap::from([
            ("critical".to_string(), 0),
            ("normal".to_string(), 1),
        ]))
        .level("critical")
        .transport(transport.clone())
        .build();

    logger.configure(LoggerOptions::new().level("normal"));
    logger.log(entry("normal"));
    logger.flush().unwrap();

    assert_eq!(transport.log_count(), 1);
}

#[test]
fn an_already_attached_transport_does_not_replace_the_current_ones() {
    let mock = MockTransport::new();
    let live = LoggerTransport::new(mock.clone());
    let logger = Logger::builder().transport(live.clone()).build();

    logger.configure(LoggerOptions::new().level("debug").transport(live));
    logger.log(entry("debug"));
    logger.flush().unwrap();

    assert_eq!(mock.log_count(), 1);
}

#[test]
fn an_already_attached_transport_is_left_out_of_a_new_list() {
    let old = MockTransport::new();
    let used = LoggerTransport::new(old.clone());
    let logger = Logger::builder().transport(used.clone()).build();
    let new = MockTransport::new();

    logger.configure(LoggerOptions::new().transport(used).transport(new.clone()));
    logger.log(entry("info"));
    logger.flush().unwrap();

    assert_eq!(old.log_count(), 0);
    assert_eq!(new.log_count(), 1);
}

#[test]
fn clear_transports_removes_every_transport() {
    let transport = MockTransport::new();
    let logger = Logger::builder().transport(transport.clone()).build();

    logger.clear_transports();
    logger.log(entry("info"));
    logger.flush().unwrap();

    assert_eq!(transport.log_count(), 0);
}
