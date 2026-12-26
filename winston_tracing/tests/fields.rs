//! How event and span fields map to an entry's message and metadata.

mod common;

use std::fmt;

use common::Capture;
use logform::LogInfo;
use serde_json::{json, Value};
use tracing_subscriber::prelude::*;
use winston::default_spawner;
use winston_tracing::DirectLayer;

/// The only entry that `emit` produces.
fn entry_from(emit: impl FnOnce()) -> LogInfo {
    let capture = Capture::default();
    let layer = DirectLayer::builder(default_spawner())
        .transport(capture.clone())
        .build();
    let subscriber = tracing_subscriber::registry().with(layer.clone());
    tracing::subscriber::with_default(subscriber, emit);
    layer.flush();
    let mut entries = capture.entries();
    assert_eq!(entries.len(), 1, "expected one entry, got {entries:?}");
    entries.remove(0)
}

#[test]
fn an_event_carries_its_location() {
    let line = line!() + 1;
    let entry = entry_from(|| tracing::info!("here"));

    assert_eq!(entry.meta["target"], module_path!());
    assert_eq!(entry.meta["file"], file!());
    assert_eq!(entry.meta["line"], line);
    assert!(!entry.meta.contains_key("module_path"));
}

#[test]
fn a_custom_target_keeps_the_module_path() {
    let entry = entry_from(|| tracing::info!(target: "audit", "here"));

    assert_eq!(entry.meta["target"], "audit");
    assert_eq!(entry.meta["module_path"], module_path!());
}

#[test]
fn an_events_own_fields_win_over_its_location() {
    let entry = entry_from(|| {
        tracing::info!(file = "photo.png", line = 3, target = "s3", "stored");
    });

    assert_eq!(entry.meta["file"], "photo.png");
    assert_eq!(entry.meta["line"], 3);
    assert_eq!(entry.meta["target"], "s3");
}

#[test]
fn an_events_location_wins_over_inherited_fields() {
    let entry = entry_from(|| {
        let span = tracing::info_span!("upload", file = "photo.png", target = "s3", line = 0);
        let _entered = span.enter();
        tracing::info!("stored");
    });

    assert_eq!(entry.meta["file"], file!());
    assert_eq!(entry.meta["target"], module_path!());
    assert_ne!(entry.meta["line"], 0);
}

#[test]
fn a_span_field_named_module_path_is_not_the_events_location() {
    let entry = entry_from(|| {
        let span = tracing::info_span!("load", module_path = "plugins/a");
        let _entered = span.enter();
        tracing::info!("loaded");
    });

    assert!(!entry.meta.contains_key("module_path"));
    assert_eq!(entry.meta["target"], module_path!());
}

#[test]
fn a_record_without_a_location_does_not_take_one_from_a_span() {
    let entry = entry_from(|| {
        let span = tracing::info_span!(
            "upload",
            file = "photo.png",
            line = 0,
            module_path = "m",
            user = "ada"
        );
        let _entered = span.enter();
        tracing_log::format_trace(
            &log::Record::builder()
                .args(format_args!("from log"))
                .level(log::Level::Warn)
                .target("dependency::io")
                .build(),
        )
        .unwrap();
    });

    assert!(!entry.meta.contains_key("file"));
    assert!(!entry.meta.contains_key("line"));
    assert!(!entry.meta.contains_key("module_path"));
    assert_eq!(entry.meta["target"], "dependency::io");
    assert_eq!(entry.meta["user"], "ada");
}

#[test]
fn a_span_field_named_message_is_not_the_events_message() {
    let entry = entry_from(|| {
        let span = tracing::info_span!("job", message = "about the span");
        let _entered = span.enter();
        tracing::info!(code = 7);
    });

    assert_eq!(entry.message, "");
    assert_eq!(entry.meta["meta_message"], "about the span");
    assert!(!entry.meta.contains_key("message"));
}

#[test]
fn fields_named_level_do_not_replace_the_severity() {
    let entry = entry_from(|| {
        let span = tracing::info_span!("game", level = "ice");
        let _entered = span.enter();
        tracing::warn!(level = "lava", "entered");
    });

    assert_eq!(entry.level, "warn");
    assert_eq!(entry.meta["meta_level"], "lava");
    assert_eq!(entry.to_flat_value()["level"], "warn");
}

#[test]
fn closer_scopes_override_outer_ones() {
    let entry = entry_from(|| {
        let outer = tracing::info_span!("outer", a = "outer", b = "outer", c = "outer");
        let _outer = outer.enter();
        let inner = tracing::info_span!("inner", b = "inner", c = "inner");
        let _inner = inner.enter();
        tracing::info!(c = "event", "nested");
    });

    assert_eq!(entry.meta["span"], "inner");
    assert_eq!(entry.meta["a"], "outer");
    assert_eq!(entry.meta["b"], "inner");
    assert_eq!(entry.meta["c"], "event");
}

#[test]
fn numbers_json_cannot_hold_become_strings() {
    let entry = entry_from(|| {
        tracing::info!(
            nan = f64::NAN,
            inf = f64::NEG_INFINITY,
            big = u128::MAX,
            ok = 1.5,
            "numbers"
        );
    });

    assert_eq!(entry.meta["nan"], "NaN");
    assert_eq!(entry.meta["inf"], "-inf");
    assert_eq!(entry.meta["big"], u128::MAX.to_string());
    assert_eq!(entry.meta["ok"], 1.5);
}

#[test]
fn a_value_whose_debug_output_is_empty_is_kept() {
    #[derive(Debug)]
    enum Queue {
        Empty,
    }

    let entry = entry_from(|| {
        let span = tracing::info_span!("poll", later = tracing::field::Empty);
        let _entered = span.enter();
        tracing::info!(queue = ?Queue::Empty, "polled");
    });

    assert_eq!(entry.meta["queue"], "Empty");
    assert!(!entry.meta.contains_key("later"));
}

#[derive(Debug)]
struct Failure(&'static str, Option<Box<Failure>>);

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Failure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.1.as_deref().map(|e| e as _)
    }
}

#[test]
fn an_error_and_its_sources_are_one_string() {
    let root = Failure("refused", None);
    let entry = entry_from(|| tracing::error!(err = &root as &dyn std::error::Error, "failed"));
    assert_eq!(entry.meta["err"], "refused");

    let middle = Failure("connect", Some(Box::new(root)));
    let top = Failure("query", Some(Box::new(middle)));
    let entry = entry_from(|| tracing::error!(err = &top as &dyn std::error::Error, "failed"));
    assert_eq!(entry.meta["err"], "query: connect: refused");
}

#[test]
fn a_record_from_the_log_crate_keeps_its_own_location() {
    let entry = entry_from(|| {
        tracing_log::format_trace(
            &log::Record::builder()
                .args(format_args!("from log"))
                .level(log::Level::Warn)
                .target("dependency::io")
                .module_path(Some("dependency"))
                .file(Some("src/io.rs"))
                .line(Some(12))
                .build(),
        )
        .unwrap();
    });

    assert_eq!(entry.level, "warn");
    assert_eq!(entry.message, "from log");
    let meta = Value::Object(entry.meta.to_json_object());
    assert_eq!(
        meta,
        json!({
            "target": "dependency::io",
            "module_path": "dependency",
            "file": "src/io.rs",
            "line": 12,
        })
    );
}
