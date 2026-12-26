//! What a write leaves behind when the server, the network or an entry is at
//! fault.

// The stub can do more than these tests ask of it.
#[allow(dead_code)]
mod support;

use serde_json::json;
use std::time::Duration;
use support::{FakeMongo, Fault};
use winston_mongodb::{
    mongodb::bson::doc, mongodb::bson::Document, mongodb::Client, MongoDBTransport,
    MongoDBTransportBuilder,
};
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
async fn a_refused_index_does_not_fail_a_write() {
    let server = FakeMongo::start();
    server.state().refuse_indexes = true;

    transport(&server).log(entry("a")).await.unwrap();

    assert_eq!(server.state().messages(), ["a"]);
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
    // Its background request would take a second connection from the pool.
    let mut transport = builder(&server).create_indexes(false).build();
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

fn index_keys() -> [Document; 2] {
    [doc! { "timestamp": 1 }, doc! { "level": 1, "timestamp": 1 }]
}

#[tokio::test]
async fn the_first_write_has_the_indexes_created() {
    let server = FakeMongo::start();
    transport(&server).log(entry("a")).await.unwrap();

    let created = tokio::time::timeout(Duration::from_secs(5), async {
        while server.state().indexes.len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    created.await.expect("the indexes were never created");
    assert_eq!(server.state().index_requests, index_keys());
}

#[tokio::test]
async fn ensuring_indexes_reports_a_refusal_and_attempts_them_all() {
    let server = FakeMongo::start();
    server.state().refuse_indexes = true;

    let err = transport(&server).ensure_indexes().await.unwrap_err();

    assert!(err.to_string().contains("not authorized"), "{err}");
    assert_eq!(server.state().index_requests, index_keys());
}

#[tokio::test]
async fn an_entry_may_have_a_language() {
    let server = FakeMongo::start();
    let mut transport = transport(&server);
    transport.ensure_indexes().await.unwrap();
    let mut rust = entry("compiled");
    rust.info.meta.insert("language", json!("rust"));

    transport.log(rust).await.unwrap();

    let requested = server.state().index_requests.clone();
    assert!(
        requested.iter().all(|key| !key.contains_key("message")),
        "{requested:?}"
    );
}

#[tokio::test]
async fn a_text_index_that_was_asked_for_leaves_an_entrys_language_alone() {
    let server = FakeMongo::start();
    let mut transport = builder(&server).text_index(true).build();
    transport.ensure_indexes().await.unwrap();
    let mut rust = entry("compiled");
    rust.info.meta.insert("language", json!("rust"));

    transport.log(rust).await.unwrap();

    let text = doc! { "message": "text" };
    assert!(server.state().index_requests.contains(&text));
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
