//! What a write leaves behind when the server, the network or an entry is at
//! fault.

// The stub can do more than these tests ask of it.
#[allow(dead_code)]
mod support;

use support::FakeMongo;
use winston_mongodb::MongoDBTransport;
use winston_transport::{FormattedEntry, Ingestible, LogInfo, LogQuery, Queryable, Transport};

fn entry(message: &str) -> FormattedEntry {
    FormattedEntry::new(LogInfo::new("info", message), None)
}

fn transport(server: &FakeMongo) -> MongoDBTransport {
    MongoDBTransport::builder(&server.uri, "db", "logs").build()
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
