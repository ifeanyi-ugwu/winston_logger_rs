//! What a write leaves behind when the server, the network or an entry is at
//! fault.

// The stub can do more than these tests ask of it.
#[allow(dead_code)]
mod support;

use std::time::Duration;
use support::{FakeMongo, Fault};
use winston_mongodb::{mongodb::Client, MongoDBTransport, MongoDBTransportBuilder};
use winston_transport::{FormattedEntry, Ingestible, LogInfo, LogQuery, Queryable, Transport};

fn entry(message: &str) -> FormattedEntry {
    FormattedEntry::new(LogInfo::new("info", message), None)
}

fn builder(server: &FakeMongo) -> MongoDBTransportBuilder {
    MongoDBTransport::builder(&server.uri, "db", "logs")
}

fn transport(server: &FakeMongo) -> MongoDBTransport {
    builder(server).build()
}

#[tokio::test]
async fn a_server_that_stops_answering_fails_the_write_and_is_tried_again() {
    let server = FakeMongo::start();
    server.state().faults.push_back(Fault::Hang);
    let mut transport = builder(&server)
        .write_timeout(Duration::from_millis(300))
        .build();

    let err = transport.log(entry("a")).await.unwrap_err();
    assert!(!err.is_permanent());
    let err = err.downcast_ref::<std::io::Error>().unwrap();
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);

    transport.log(entry("a")).await.unwrap();
    assert_eq!(server.state().messages(), ["a"]);
}

#[test]
fn a_transport_built_in_a_runtime_writes_from_any_executor() {
    let server = FakeMongo::start();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let mut transport = runtime.block_on(async { transport(&server) });

    futures::executor::block_on(transport.log(entry("a"))).unwrap();

    let mut source = transport.query_handle().query(&LogQuery::all()).unwrap();
    let read = futures::executor::block_on(source.next_dyn()).unwrap();
    assert_eq!(read.unwrap().message, "a");
}

#[test]
fn a_write_without_a_runtime_is_an_error() {
    let server = FakeMongo::start();
    let mut transport = transport(&server);

    let err = futures::executor::block_on(transport.log(entry("a"))).unwrap_err();

    assert!(err.is_permanent());
    assert!(err.to_string().contains("tokio runtime"), "{err}");
}

#[tokio::test]
async fn a_transport_and_its_handles_share_one_connection() {
    let server = FakeMongo::start();
    let mut transport = transport(&server);
    transport.log(entry("a")).await.unwrap();
    for message in ["b", "c"] {
        let ingest = transport.ingest_handle();
        ingest
            .ingest(vec![LogInfo::new("info", message)])
            .await
            .unwrap();
    }
    let mut source = transport.query_handle().query(&LogQuery::all()).unwrap();
    while source.next_dyn().await.unwrap().is_some() {}

    let mut connections = server.state().connections.clone();
    assert_eq!(connections.len(), 4);
    connections.dedup();
    assert_eq!(connections.len(), 1, "{connections:?}");
}

#[tokio::test]
async fn a_client_of_the_applications_is_used_as_it_is() {
    let server = FakeMongo::start();
    let client = Client::with_uri_str(&server.uri).await.unwrap();

    MongoDBTransport::builder_with_client(client, "db", "logs")
        .build()
        .log(entry("a"))
        .await
        .unwrap();

    assert_eq!(server.state().messages(), ["a"]);
}
