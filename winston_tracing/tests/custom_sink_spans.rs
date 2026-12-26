//! A sink written outside winston that opens spans.

mod common;

use std::{
    sync::{Arc, Mutex},
    thread,
};

use common::finishes;
use futures::future::BoxFuture;
use logform::FormattedEntry;
use tracing_subscriber::prelude::*;
use winston::{Logger, LoggerTransport, Offer, Sink};
use winston_tracing::{prelude::*, SpanEvents};

/// Opens a span for each entry and has another thread drop it.
#[derive(Clone, Default)]
struct HandsOffSpan(Arc<Mutex<Vec<String>>>);

impl Sink<FormattedEntry> for HandsOffSpan {
    fn offer(&self, entry: FormattedEntry) -> Offer {
        let written = {
            let mut entries = self.0.lock().unwrap();
            entries.push(entry.info.message);
            entries.len()
        };
        // Bounded, so that a feedback loop fails on its count.
        if written < 10 {
            let span = tracing::info_span!("write");
            thread::spawn(move || drop(span)).join().unwrap();
        }
        Offer::Accepted
    }

    fn flush(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

#[test]
fn a_sinks_span_closed_on_another_thread_is_not_logged() {
    let sink = HandsOffSpan::default();
    let logger = Logger::builder()
        .transport(LoggerTransport::from_sink(sink.clone()))
        .build();
    tracing_subscriber::registry()
        .with(
            logger
                .layer()
                .with_span_events(SpanEvents::default().on_new().on_close()),
        )
        .init();

    finishes("an event", || tracing::info!("request"));

    assert_eq!(*sink.0.lock().unwrap(), ["request"]);
}
