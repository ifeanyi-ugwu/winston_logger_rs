//! A level name the table lacks counts as unset.

mod common;

use std::collections::HashMap;
use std::process::Command;

use common::MockTransport;
use logform::LogInfo;
use winston::{Logger, LoggerOptions, LoggerTransport};

fn table(levels: &[(&str, u8)]) -> HashMap<String, u8> {
    levels.iter().map(|(n, s)| (n.to_string(), *s)).collect()
}

fn custom() -> HashMap<String, u8> {
    table(&[("critical", 0), ("normal", 1)])
}

/// The levels of `candidates` that reach `transport`, which must agree with
/// `is_level_enabled`.
fn admitted<'a>(
    logger: &Logger,
    transport: &MockTransport,
    candidates: &[&'a str],
) -> Vec<&'a str> {
    transport.logs.lock().unwrap().clear();
    for level in candidates {
        logger.log(LogInfo::new(*level, *level));
    }
    logger.flush().unwrap();
    let delivered: Vec<&str> = candidates
        .iter()
        .copied()
        .filter(|level| transport.has_message(level))
        .collect();
    let enabled: Vec<&str> = candidates
        .iter()
        .copied()
        .filter(|level| logger.is_level_enabled(level))
        .collect();
    assert_eq!(delivered, enabled);
    delivered
}

const CUSTOM: &[&str] = &["critical", "normal", "info"];
const STANDARD: &[&str] = &["error", "warn", "info", "debug"];

fn with_transport(options: LoggerOptions) -> (Logger, MockTransport) {
    let transport = MockTransport::new();
    let logger = Logger::new(Some(options.transport(transport.clone())));
    (logger, transport)
}

#[test]
fn a_table_without_info_and_no_level_admits_the_whole_table() {
    let (logger, t) = with_transport(LoggerOptions::new().levels(custom()));
    assert_eq!(admitted(&logger, &t, CUSTOM), ["critical", "normal"]);
}

#[test]
fn a_table_with_info_and_no_level_uses_info() {
    let levels = table(&[("fatal", 0), ("info", 1), ("noise", 2)]);
    let (logger, t) = with_transport(LoggerOptions::new().levels(levels));
    assert_eq!(
        admitted(&logger, &t, &["fatal", "info", "noise"]),
        ["fatal", "info"]
    );
}

#[test]
fn a_level_the_table_has_filters() {
    let (logger, t) = with_transport(LoggerOptions::new().levels(custom()).level("critical"));
    assert_eq!(admitted(&logger, &t, CUSTOM), ["critical"]);
}

#[test]
fn a_level_table_change_keeps_logging() {
    let (logger, t) = with_transport(LoggerOptions::new());
    logger.configure(LoggerOptions::new().levels(custom()));
    assert_eq!(admitted(&logger, &t, CUSTOM), ["critical", "normal"]);
}

#[test]
fn the_order_of_level_and_table_changes_does_not_matter() {
    let (first, a) = with_transport(LoggerOptions::new());
    first.configure(LoggerOptions::new().level("critical"));
    first.configure(LoggerOptions::new().levels(custom()));

    let (second, b) = with_transport(LoggerOptions::new());
    second.configure(LoggerOptions::new().levels(custom()));
    second.configure(LoggerOptions::new().level("critical"));

    assert_eq!(admitted(&first, &a, CUSTOM), ["critical"]);
    assert_eq!(admitted(&second, &b, CUSTOM), ["critical"]);
}

#[test]
fn a_level_applies_again_under_a_table_that_has_it() {
    let (logger, t) = with_transport(LoggerOptions::new().level("warn"));
    logger.configure(LoggerOptions::new().levels(custom()));
    assert_eq!(admitted(&logger, &t, CUSTOM), ["critical", "normal"]);

    logger.configure(LoggerOptions::new().levels(table(&[("error", 0), ("warn", 1), ("info", 2)])));
    assert_eq!(admitted(&logger, &t, STANDARD), ["error", "warn"]);
}

#[test]
fn a_misspelled_level_behaves_as_info() {
    let (logger, t) = with_transport(LoggerOptions::new().level("debgu"));
    assert_eq!(admitted(&logger, &t, STANDARD), ["error", "warn", "info"]);
}

#[test]
fn a_misspelled_transport_level_uses_the_logger_level() {
    let transport = MockTransport::new();
    let logger = Logger::builder()
        .level("warn")
        .transport(LoggerTransport::new(transport.clone()).with_level("eror"))
        .build();
    assert_eq!(admitted(&logger, &transport, STANDARD), ["error", "warn"]);
}

#[test]
fn an_empty_table_admits_nothing() {
    let (logger, t) = with_transport(LoggerOptions::new().levels(HashMap::new()));
    assert!(admitted(&logger, &t, STANDARD).is_empty());
}

const CHILD: &str = "WINSTON_TEST_LEVEL_REPORT_CHILD";
const RAN: &str = "child ran";

/// What `case` writes to stderr, run in a process of its own.
fn stderr_of(case: &str, body: fn()) -> String {
    if std::env::var(CHILD).as_deref() == Ok(case) {
        body();
        eprintln!("{RAN}");
        std::process::exit(0);
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "--nocapture", case])
        .env(CHILD, case)
        .output()
        .unwrap();
    assert!(output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    // A name matching no test runs nothing, which would report nothing.
    assert!(stderr.contains(RAN), "{case} did not run: {stderr}");
    stderr
}

#[test]
fn an_unknown_level_is_reported_once_for_each_change() {
    let stderr = stderr_of("an_unknown_level_is_reported_once_for_each_change", || {
        let logger = Logger::builder().level("nope").build();
        let transport = LoggerTransport::new(MockTransport::new()).with_level("eror");
        let handle = logger.add_transport(transport);
        logger.add_transport(MockTransport::new());
        logger.remove_transport(handle);
    });
    assert_eq!(
        stderr
            .matches(r#"level "nope" is not in the level table; using "info""#)
            .count(),
        1,
        "{stderr}"
    );
    assert_eq!(
        stderr.matches(r#"transport level "eror""#).count(),
        1,
        "{stderr}"
    );
}

#[test]
fn an_unset_level_is_not_reported() {
    let stderr = stderr_of("an_unset_level_is_not_reported", || {
        let logger = Logger::builder().levels(custom()).build();
        logger.add_transport(MockTransport::new());
        logger.configure(LoggerOptions::new().levels(custom()));
    });
    assert!(!stderr.contains("level table"), "{stderr}");
}

#[test]
fn configure_reports_what_it_changes() {
    let stderr = stderr_of("configure_reports_what_it_changes", || {
        let logger = Logger::builder()
            .transport(LoggerTransport::new(MockTransport::new()).with_level("warn"))
            .build();
        logger.configure(LoggerOptions::new().level("nope"));
        logger.configure(LoggerOptions::new().level("error"));
        logger.configure(LoggerOptions::new().levels(custom()));
        logger.configure(LoggerOptions::new().format(logform::json()));
    });
    for report in [
        r#"level "nope" is not in the level table"#,
        r#"level "error" is not in the level table"#,
        r#"transport level "warn""#,
    ] {
        assert_eq!(stderr.matches(report).count(), 1, "{report}: {stderr}");
    }
}

#[test]
fn an_empty_table_is_reported_without_a_level() {
    let stderr = stderr_of("an_empty_table_is_reported_without_a_level", || {
        let transport = LoggerTransport::new(MockTransport::new()).with_level("warn");
        Logger::builder()
            .levels(HashMap::new())
            .transport(transport)
            .build();
    });
    assert_eq!(
        stderr.matches("the level table is empty").count(),
        1,
        "{stderr}"
    );
    assert!(!stderr.contains("transport level"), "{stderr}");
}
