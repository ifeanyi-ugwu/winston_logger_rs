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

fn custom_logger() -> Logger {
    Logger::builder()
        .levels(custom())
        .transport(MockTransport::new())
        .build()
}

/// The stderr lines that report `name` as missing from the table.
fn reports_of(stderr: &str, name: &str) -> usize {
    stderr
        .matches(&format!(
            "level {name:?} is not in the level table; entries"
        ))
        .count()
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
        let handle = logger.add_transport(transport).unwrap();
        logger.add_transport(MockTransport::new()).unwrap();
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
        logger.add_transport(MockTransport::new()).unwrap();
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

#[test]
fn an_unknown_entry_level_is_reported_once_however_it_is_logged() {
    let case = "an_unknown_entry_level_is_reported_once_however_it_is_logged";
    let stderr = stderr_of(case, || {
        let logger = custom_logger();
        for _ in 0..3 {
            logger.log(LogInfo::new("info", "direct"));
            winston::log!(logger, debug, "macro");
            logger.log_lazy("trace", || unreachable!("the level is off"));
        }
        let child = logger.child(Default::default());
        logger.add_transport(MockTransport::new()).unwrap();
        child.log(LogInfo::new("info", "from a child"));
        std::thread::scope(|scope| {
            for _ in 0..16 {
                scope.spawn(|| logger.log(LogInfo::new("warn", "racing")));
            }
        });
    });
    for name in ["info", "debug", "trace", "warn"] {
        assert_eq!(reports_of(&stderr, name), 1, "{name}: {stderr}");
    }
}

#[test]
fn a_new_table_reports_again_and_known_or_empty_ones_do_not() {
    let case = "a_new_table_reports_again_and_known_or_empty_ones_do_not";
    let stderr = stderr_of(case, || {
        let logger = custom_logger();
        logger.configure(LoggerOptions::new().level("critical"));
        logger.log(LogInfo::new("normal", "known and filtered out"));
        logger.log(LogInfo::new("info", "unknown"));
        logger.configure(LoggerOptions::new().levels(custom()));
        logger.log(LogInfo::new("info", "unknown to the new table"));
        logger.configure(LoggerOptions::new().levels(HashMap::new()));
        logger.log(LogInfo::new("warn", "nothing is logged"));
    });
    assert_eq!(reports_of(&stderr, "info"), 2, "{stderr}");
    assert_eq!(reports_of(&stderr, "normal"), 0, "{stderr}");
    assert_eq!(reports_of(&stderr, "warn"), 0, "{stderr}");
}

#[test]
fn reported_names_are_bounded_and_escaped() {
    let stderr = stderr_of("reported_names_are_bounded_and_escaped", || {
        let logger = custom_logger();
        logger.is_level_enabled("forged\n[winston] line");
        // Each é is two bytes, so the cut at 64 falls inside one.
        logger.is_level_enabled(&format!("a{}", "é".repeat(100)));
        for i in 0..40 {
            logger.is_level_enabled(&format!("level-{i}"));
        }
    });
    assert_eq!(
        stderr.matches("entries at it are dropped").count(),
        16,
        "{stderr}"
    );
    assert_eq!(
        stderr.matches("no others are reported").count(),
        1,
        "{stderr}"
    );
    assert!(stderr.contains(r"forged\n[winston] line"), "{stderr}");
    assert!(!stderr.contains(&"é".repeat(33)), "{stderr}");
}

#[cfg(feature = "async-log")]
#[test]
fn log_async_reports_an_unknown_entry_level() {
    let stderr = stderr_of("log_async_reports_an_unknown_entry_level", || {
        let logger = custom_logger();
        futures::executor::block_on(logger.log_async(LogInfo::new("info", "async")));
    });
    assert_eq!(reports_of(&stderr, "info"), 1, "{stderr}");
}

#[cfg(feature = "log-backend")]
#[test]
fn the_log_backend_reports_an_unknown_entry_level() {
    let stderr = stderr_of("the_log_backend_reports_an_unknown_entry_level", || {
        winston::init(custom_logger());
        winston::register_with_log().unwrap();
        log::info!("from the log crate");
        log::info!("again");
    });
    assert_eq!(reports_of(&stderr, "info"), 1, "{stderr}");
}

#[test]
fn delivery_reports_an_unknown_level_that_skipped_the_pre_filter() {
    let case = "delivery_reports_an_unknown_level_that_skipped_the_pre_filter";
    let stderr = stderr_of(case, || {
        let unfiltered = custom_logger();
        unfiltered.log_prechecked(LogInfo::new("info", "unfiltered"));

        // Held under the standard table, delivered under one without `info`.
        let held = Logger::new(None);
        held.log(LogInfo::new("info", "held"));
        held.configure(LoggerOptions::new().levels(custom()));
        held.add_transport(MockTransport::new()).unwrap();
    });
    assert_eq!(reports_of(&stderr, "info"), 2, "{stderr}");
}
