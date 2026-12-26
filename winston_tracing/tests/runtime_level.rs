//! Its own binary: a subscriber registered by another test rebuilds the
//! process-wide callsite cache this test depends on.

mod common;

use std::sync::Arc;

use common::Capture;
use tracing_subscriber::prelude::*;
use winston::{Logger, LoggerOptions};
use winston_tracing::prelude::*;

#[test]
fn a_level_raised_at_runtime_reaches_a_callsite_already_seen() {
    let capture = Capture::default();
    let logger = Arc::new(
        Logger::builder()
            .level("info")
            .transport(capture.clone())
            .build(),
    );
    let _guard = tracing_subscriber::registry()
        .with(Arc::clone(&logger).layer())
        .set_default();

    for round in 0..2 {
        tracing::debug!(round, "detail");
        logger.configure(Some(LoggerOptions {
            level: Some("debug".to_string()),
            transports: None,
            levels: None,
            format: None,
        }));
    }
    logger.flush().unwrap();

    assert_eq!(capture.meta()["round"], 1);
}
