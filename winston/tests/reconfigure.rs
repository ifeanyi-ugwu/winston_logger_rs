//! `configure` changes what the options set and keeps the rest.

mod common;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use common::MockTransport;
use logform::{FormattedEntry, LogInfo, Meta};
use winston::{Logger, LoggerOptions, LoggerTransport, Medium, Transport, TransportResult};

/// A writer whose bytes the test can read back.
#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Shared {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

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
    logger.add_transport(transport.clone()).unwrap();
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
fn a_listed_live_transport_keeps_running_and_an_unlisted_one_closes() {
    let (kept, unlisted, added) = (
        MockTransport::new(),
        MockTransport::new(),
        MockTransport::new(),
    );
    let live = LoggerTransport::new(kept.clone());
    let logger = Logger::builder().transport(unlisted.clone()).build();
    let handle = logger.add_transport(live.clone()).unwrap();

    logger.configure(
        LoggerOptions::new()
            .transport(live)
            .transport(added.clone()),
    );
    logger.log(entry("info"));
    logger.flush().unwrap();

    assert_eq!(kept.log_count(), 1);
    assert_eq!(added.log_count(), 1);
    assert_eq!(unlisted.log_count(), 0);
    assert_eq!(logger.transport_stats(handle).unwrap().dispatched_total, 1);
    assert!(logger.remove_transport(handle));
}

#[test]
fn a_carried_transport_takes_the_level_of_the_listed_clone() {
    let mock = MockTransport::new();
    let live = LoggerTransport::new(mock.clone());
    let logger = Logger::builder().transport(live.clone()).build();

    logger.configure(LoggerOptions::new().transport(live.with_level("error")));
    logger.log(entry("info"));
    logger.log(entry("error"));
    logger.flush().unwrap();

    assert_eq!(mock.log_count(), 1);
}

#[test]
fn a_transport_listed_twice_receives_each_entry_once() {
    let mock = MockTransport::new();
    let live = LoggerTransport::new(mock.clone());
    let logger = Logger::builder().transport(live.clone()).build();

    logger.configure(LoggerOptions::new().transport(live.clone()).transport(live));
    logger.log(entry("info"));
    logger.flush().unwrap();

    assert_eq!(mock.log_count(), 1);
}

#[test]
fn a_transport_of_another_logger_or_a_removed_one_keeps_the_current_set() {
    let other = LoggerTransport::new(MockTransport::new());
    let _owner = Logger::builder().transport(other.clone()).build();
    let removed = LoggerTransport::new(MockTransport::new());
    let current = MockTransport::new();
    let logger = Logger::builder().transport(current.clone()).build();
    let handle = logger.add_transport(removed.clone()).unwrap();
    logger.remove_transport(handle);

    logger.configure(LoggerOptions::new().transport(other));
    logger.configure(LoggerOptions::new().transport(removed));
    logger.log(entry("info"));
    logger.flush().unwrap();

    assert_eq!(current.log_count(), 1);
}

#[test]
fn a_direct_sink_carries_over() {
    let written = Shared::default();
    let live = LoggerTransport::from_sink(winston::WriteSink::new(written.clone()));
    let logger = Logger::builder().transport(live.clone()).build();

    logger.configure(LoggerOptions::new().transport(live));
    logger.log(entry("info"));
    logger.flush().unwrap();

    let written = String::from_utf8(written.0.lock().unwrap().clone()).unwrap();
    assert_eq!(written.lines().count(), 1);
}

#[test]
fn a_transport_carried_over_while_logging_receives_every_entry() {
    let mock = MockTransport::new();
    let live = LoggerTransport::new(mock.clone());
    let logger = Logger::builder().transport(live.clone()).build();

    let writer = {
        let logger = logger.clone();
        std::thread::spawn(move || {
            for _ in 0..2000 {
                logger.log(entry("info"));
            }
        })
    };
    for _ in 0..500 {
        logger.configure(LoggerOptions::new().transport(live.clone()));
    }
    writer.join().unwrap();
    logger.close();

    assert_eq!(mock.log_count(), 2000);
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

#[test]
fn a_changed_queue_capacity_on_a_carried_transport_is_reported() {
    const CHILD: &str = "WINSTON_TEST_CARRIED_CAPACITY_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let live = LoggerTransport::new(MockTransport::new());
        let logger = Logger::builder().transport(live.clone()).build();
        logger.configure(LoggerOptions::new().transport(live.with_queue_capacity(7)));
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "--nocapture",
            "a_changed_queue_capacity_on_a_carried_transport_is_reported",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        stderr.matches("keeps its queue capacity").count(),
        1,
        "{stderr}"
    );
}

#[test]
fn a_carried_transport_takes_the_format_of_the_listed_clone() {
    let written = Rendered::default();
    let live = LoggerTransport::new(written.clone());
    let logger = Logger::builder().transport(live.clone()).build();

    let listed = live.with_format(logform::printf(|info| format!("listed {}", info.message)));
    logger.configure(LoggerOptions::new().transport(listed));
    logger.log(entry("info"));
    logger.flush().unwrap();

    assert_eq!(*written.0.lock().unwrap(), ["listed message"]);
}
