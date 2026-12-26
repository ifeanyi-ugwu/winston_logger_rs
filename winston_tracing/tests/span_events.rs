//! Entries for spans opening and closing.

mod common;

use std::sync::Arc;

use common::Capture;
use logform::LogInfo;
use tracing_subscriber::prelude::*;
use winston::Logger;
use winston_tracing::{prelude::*, SpanEvents};

fn entries_from(level: &str, events: SpanEvents, emit: impl FnOnce()) -> Vec<LogInfo> {
    let capture = Capture::default();
    let logger = Arc::new(
        Logger::builder()
            .level(level)
            .transport(capture.clone())
            .build(),
    );
    let subscriber =
        tracing_subscriber::registry().with(Arc::clone(&logger).layer().with_span_events(events));
    tracing::subscriber::with_default(subscriber, emit);
    logger.flush().unwrap();
    capture.entries()
}

#[test]
fn open_and_close_entries_carry_the_enclosing_spans_fields() {
    let events = SpanEvents::default().on_new().on_close();
    let entries = entries_from("debug", events, || {
        let request = tracing::trace_span!("request", request_id = "abc", table = "none");
        let _request = request.enter();
        let query = tracing::info_span!("db_query", table = "users");
        let _query = query.enter();
    });

    assert_eq!(entries.len(), 2, "the trace span is below the level");
    for entry in entries {
        assert_eq!(entry.message, "db_query");
        assert_eq!(entry.meta["request_id"], "abc");
        assert_eq!(entry.meta["table"], "users");
        assert_eq!(entry.meta["span"], "request");
    }
}

#[test]
fn a_root_span_has_no_enclosing_span() {
    let entries = entries_from("info", SpanEvents::default().on_new(), || {
        tracing::info_span!("root");
    });

    assert!(!entries[0].meta.contains_key("span"));
}

#[test]
fn a_duration_keeps_fractions_of_a_millisecond() {
    let entries = entries_from("info", SpanEvents::default().on_close(), || {
        tracing::info_span!("quick");
    });

    let duration = entries[0].meta["duration_ms"].as_f64().unwrap();
    assert!(duration > 0.0, "got {duration}");
}

#[test]
fn a_duration_is_the_closing_spans_own() {
    let entries = entries_from("info", SpanEvents::default().on_close(), || {
        let outer = tracing::info_span!("outer", duration_ms = "recorded");
        let _outer = outer.enter();
        tracing::info_span!("inner");
    });

    assert_eq!(entries[0].message, "inner");
    assert!(entries[0].meta["duration_ms"].is_f64());
    assert_eq!(entries[1].message, "outer");
    assert_eq!(entries[1].meta["duration_ms"], "recorded");
}

#[test]
fn a_spans_location_wins_over_inherited_fields_but_not_its_own() {
    let entries = entries_from("info", SpanEvents::default().on_new(), || {
        let outer = tracing::info_span!("outer", file = "photo.png");
        let _outer = outer.enter();
        tracing::info_span!("inner");
    });

    assert_eq!(entries[0].meta["file"], "photo.png");
    assert_eq!(entries[1].message, "inner");
    assert_eq!(entries[1].meta["file"], file!());
}

#[test]
fn a_span_does_not_inherit_a_module_path() {
    let entries = entries_from("info", SpanEvents::default().on_new(), || {
        let outer = tracing::info_span!("outer", module_path = "plugins/a");
        let _outer = outer.enter();
        tracing::info_span!("inner");
    });

    assert_eq!(entries[0].meta["module_path"], "plugins/a");
    assert_eq!(entries[1].message, "inner");
    assert!(!entries[1].meta.contains_key("module_path"));
}
