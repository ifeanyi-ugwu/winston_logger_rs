//! Winston layers sharing one registry with each other and with layers from
//! other crates.

mod common;

use std::sync::Arc;

use common::{Capture, Recorder};
use tracing_subscriber::{filter::LevelFilter, prelude::*};
use winston::{default_spawner, Logger};
use winston_tracing::{prelude::*, DirectLayer, SpanEvents};

fn direct(capture: &Capture) -> DirectLayer {
    DirectLayer::builder(default_spawner())
        .transport(capture.clone())
        .build()
}

fn logger(capture: &Capture, level: &str) -> Arc<Logger> {
    Arc::new(
        Logger::builder()
            .level(level)
            .transport(capture.clone())
            .build(),
    )
}

#[test]
fn stacked_layers_each_see_the_span_fields() {
    let (first, second, third) = (Capture::default(), Capture::default(), Capture::default());
    let (a, b) = (direct(&first), direct(&second));
    let logger = logger(&third, "info");
    let _guard = tracing_subscriber::registry()
        .with(a.clone())
        .with(b.clone())
        .with(
            Arc::clone(&logger)
                .layer()
                .with_span_events(SpanEvents::default().on_close()),
        )
        .set_default();

    {
        let span = tracing::info_span!("request", id = 7, status = tracing::field::Empty);
        let _entered = span.enter();
        span.record("status", 200);
        tracing::info!("handled");
    }
    a.flush();
    b.flush();
    logger.flush().unwrap();

    for capture in [&first, &second, &third] {
        let entries = capture.entries();
        assert_eq!(entries[0].message, "handled");
        assert_eq!(entries[0].meta["id"], 7);
        assert_eq!(entries[0].meta["status"], 200);
    }
    assert_eq!(third.messages(), ["handled", "request"]);
}

#[test]
fn a_layer_filtered_out_of_a_span_does_not_hide_it_from_its_neighbour() {
    let (strict, open) = (Capture::default(), Capture::default());
    let (a, b) = (direct(&strict), direct(&open));
    let _guard = tracing_subscriber::registry()
        .with(a.clone().with_filter(LevelFilter::WARN))
        .with(b.clone())
        .set_default();

    let span = tracing::info_span!("request", id = 7);
    let _entered = span.enter();
    tracing::warn!("slow");
    a.flush();
    b.flush();

    assert!(!strict.meta().contains_key("id"));
    assert_eq!(open.meta()["id"], 7);
}

#[test]
fn direct_level_leaves_other_layers_and_span_context_alone() {
    let (capture, neighbour) = (Capture::default(), Recorder::default());
    let layer = DirectLayer::builder(default_spawner())
        .level(tracing::Level::ERROR)
        .transport(capture.clone())
        .build();
    let _guard = tracing_subscriber::registry()
        .with(layer.clone())
        .with(neighbour.clone())
        .set_default();

    let span = tracing::info_span!("request", id = 7);
    let _entered = span.enter();
    tracing::debug!("detail");
    tracing::error!("failed");
    layer.flush();

    assert_eq!(neighbour.seen(), ["span request", "detail", "failed"]);
    assert_eq!(capture.messages(), ["failed"]);
    assert_eq!(capture.meta()["id"], 7);
}

#[test]
fn logger_level_leaves_other_layers_and_span_context_alone() {
    let (capture, neighbour) = (Capture::default(), Recorder::default());
    let logger = logger(&capture, "error");
    let _guard = tracing_subscriber::registry()
        .with(Arc::clone(&logger).layer())
        .with(neighbour.clone())
        .set_default();

    let span = tracing::info_span!("request", id = 7);
    let _entered = span.enter();
    tracing::debug!("detail");
    tracing::error!("failed");
    logger.flush().unwrap();

    assert_eq!(neighbour.seen(), ["span request", "detail", "failed"]);
    assert_eq!(capture.messages(), ["failed"]);
    assert_eq!(capture.meta()["id"], 7);
}
