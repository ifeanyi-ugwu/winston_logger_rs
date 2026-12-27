//! Helpers the container tests of more than one module use.

use std::env;

use logform::{FormattedEntry, LogInfo};
use testcontainers_modules::{
    mongo::Mongo,
    testcontainers::{runners::AsyncRunner, ContainerAsync},
};

pub(crate) fn fe(level: &str, msg: impl Into<String>) -> FormattedEntry {
    FormattedEntry::new(LogInfo::new(level, msg), None)
}

/// Start a throwaway MongoDB for one test and return `(guard, uri)`.
///
/// The `ContainerAsync` guard must stay alive for the duration of the test:
/// its `Drop` removes the container. Bind it (`let (_mongo, uri) = ...`) so
/// it lives to the end of the test rather than dropping immediately.
///
/// Set `WINSTON_MONGODB_TEST_URI` to run against an external MongoDB instead
/// (CI without a Docker daemon); the guard is then `None`.
pub(crate) async fn mongo_setup() -> (Option<ContainerAsync<Mongo>>, String) {
    if let Ok(uri) = env::var("WINSTON_MONGODB_TEST_URI") {
        return (None, uri);
    }

    let container = Mongo::default()
        .start()
        .await
        .expect("start MongoDB test container (is the Docker daemon running?)");
    let port = container
        .get_host_port_ipv4(27017)
        .await
        .expect("map MongoDB container port");
    let uri = format!("mongodb://127.0.0.1:{port}/?directConnection=true");
    (Some(container), uri)
}
