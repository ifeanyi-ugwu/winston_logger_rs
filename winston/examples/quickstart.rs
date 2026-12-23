//! Console and file logging, then a query.
//!
//! Run: `cargo run -p winston --example quickstart`

use winston::{
    format::{json, timestamp, FinalizeExt},
    log,
    transports::{stdout, File},
    LogQuery, Logger, LoggerTransport,
};

fn main() {
    let path = std::env::temp_dir().join("winston-quickstart.log");
    let _ = std::fs::remove_file(&path);

    let logger = Logger::builder()
        .level("info")
        .format(timestamp().finalize(json()))
        .transport(stdout())
        .transport(LoggerTransport::queryable(
            File::builder().filename(&path).build(),
        ))
        .build();

    log!(logger, info, "application started", port = 8080);
    log!(logger, warn, "disk space low", used_percent = 92);
    log!(logger, debug, "filtered out: below the info level");

    logger.flush().unwrap();

    let errors_and_warnings = LogQuery::new().levels(vec!["warn", "error"]);
    for result in logger.query_blocking(&errors_and_warnings) {
        for entry in result.result.unwrap() {
            println!("queried: [{}] {}", entry.level, entry.message);
        }
    }

    logger.close();
}
