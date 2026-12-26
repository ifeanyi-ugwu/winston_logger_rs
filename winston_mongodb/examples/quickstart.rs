//! Log to MongoDB through a retry and read the entries back.
//!
//! `docker run --rm -p 27017:27017 mongo`, then
//! `cargo run -p winston_mongodb --example quickstart`

use std::time::Duration;

use winston::{log, LogQuery, Logger, LoggerTransport};
use winston_mongodb::MongoDBTransport;
use winston_transport::Retry;

#[tokio::main]
async fn main() {
    let mongodb = MongoDBTransport::builder("mongodb://localhost:27017", "app", "logs")
        .build()
        .expect("valid options");
    let retrying = Retry::new(mongodb, Duration::from_secs(30));
    let logger = Logger::builder()
        .transport(
            LoggerTransport::queryable(retrying)
                .on_error(|op, error| eprintln!("mongodb {op:?}: {error}")),
        )
        .build();

    log!(logger, info, "application started", port = 8080);
    log!(logger, warn, "disk space low", used_percent = 92);
    logger.flush_async().await;

    let warnings = LogQuery::new().levels(vec!["warn"]);
    for result in logger.query(&warnings).await {
        for entry in result.result.expect("query") {
            println!("[{}] {}", entry.level, entry.message);
        }
    }

    logger.close_async().await;
}
