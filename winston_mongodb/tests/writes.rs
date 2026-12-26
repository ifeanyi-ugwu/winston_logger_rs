//! What a write leaves behind when the server, the network or an entry is at
//! fault.

mod support;

use std::{future::Future, pin::Pin, time::Duration};

use serde_json::json;
use support::{FakeMongo, Fault};
use winston_mongodb::{
    mongodb::{
        bson::{doc, DateTime, Document},
        Client,
    },
    MongoDBTransport, MongoDBTransportBuilder, RejectedEntries,
};
use winston_transport::{
    proxy::pipe_to_ingest, DynIngestHandle, FormattedEntry, Ingestible, LogInfo, LogQuery,
    Queryable, Retry, Transport, TransportError, TransportResult,
};

fn entry(message: &str) -> FormattedEntry {
    FormattedEntry::new(LogInfo::new("info", message), None)
}

fn entries(messages: &[&str]) -> Vec<FormattedEntry> {
    messages.iter().map(|m| entry(m)).collect()
}

fn builder(server: &FakeMongo) -> MongoDBTransportBuilder {
    MongoDBTransport::builder(&server.uri, "db", "logs")
}

fn transport(server: &FakeMongo) -> MongoDBTransport {
    builder(server).build().unwrap()
}

fn retried(server: &FakeMongo) -> Retry<MongoDBTransport> {
    Retry::new(transport(server), Duration::from_secs(5)).initial_delay(Duration::from_millis(1))
}

fn assert_rejected(err: &TransportError, index: usize) {
    assert!(err.is_permanent(), "{err}");
    let rejected = &err.downcast_ref::<RejectedEntries>().unwrap().rejected;
    let indexes: Vec<_> = rejected.iter().map(|entry| entry.index).collect();
    assert_eq!(indexes, [index], "{err}");
}

#[tokio::test]
async fn a_batch_cut_off_part_way_is_stored_once_by_its_retry() {
    let server = FakeMongo::start();
    server.state().faults.push_back(Fault::StoreThenHangUp(2));

    retried(&server)
        .log_batch(entries(&["a", "b", "c"]))
        .await
        .unwrap();

    assert_eq!(server.state().messages(), ["a", "b", "c"]);
}

#[tokio::test]
async fn a_batch_with_a_rejected_entry_is_new_each_time_it_is_logged() {
    let server = FakeMongo::start();
    server.state().reject.insert("bad".into(), 121);
    let mut transport = retried(&server);

    for _ in 0..3 {
        let err = transport.log_batch(entries(&["hit", "bad"])).await;
        assert_rejected(&err.unwrap_err(), 1);
    }

    assert_eq!(server.state().messages(), ["hit"; 3]);
}

#[tokio::test]
async fn an_entry_logged_after_one_given_up_on_is_stored_beside_it() {
    let server = FakeMongo::start();
    server.state().faults.push_back(Fault::StoreThenHangUp(1));
    let mut transport = transport(&server);

    transport.log(entry("a")).await.unwrap_err();
    transport.log(entry("b")).await.unwrap();

    assert_eq!(server.state().messages(), ["a", "b"]);
}

#[tokio::test]
async fn an_entry_equal_to_one_given_up_on_is_new_after_the_retry_window() {
    let server = FakeMongo::start();
    server.state().faults.push_back(Fault::StoreThenHangUp(1));
    let window = Duration::from_millis(20);
    let mut transport = builder(&server).retry_window(window).build().unwrap();

    transport.log(entry("hit")).await.unwrap_err();
    tokio::time::sleep(window).await;
    let logged = DateTime::now();
    transport.log(entry("hit")).await.unwrap();

    let state = server.state();
    assert_eq!(state.messages(), ["hit", "hit"]);
    let time = state.docs[1].get_datetime("timestamp").unwrap();
    assert!(*time >= logged, "dated {time}, logged at {logged}");
}

#[tokio::test]
async fn identical_entries_are_each_stored() {
    let server = FakeMongo::start();
    server.state().faults.push_back(Fault::StoreThenHangUp(1));
    let mut transport = retried(&server);

    transport.log_batch(entries(&["hit", "hit"])).await.unwrap();
    transport.log_batch(entries(&["hit", "hit"])).await.unwrap();

    assert_eq!(server.state().messages(), ["hit"; 4]);
}

#[tokio::test]
async fn an_integer_beyond_i64_is_stored_and_read_back_exactly() {
    let server = FakeMongo::start();
    let mut transport = transport(&server);
    let mut hashed = entry("hashed");
    let trace = json!({ "ids": [u64::MAX, 7, -1] });
    hashed.info.meta.insert("hash", json!(u64::MAX));
    hashed.info.meta.insert("trace", trace.clone());

    transport
        .log_batch(vec![entry("before"), hashed, entry("after")])
        .await
        .unwrap();

    assert_eq!(server.state().messages(), ["after", "before", "hashed"]);
    let mut source = transport.query_handle().query(&LogQuery::all()).unwrap();
    source.next_dyn().await.unwrap();
    let read = source.next_dyn().await.unwrap().unwrap();
    assert_eq!(read.meta.get("hash"), Some(&json!(u64::MAX)));
    assert_eq!(read.meta.get("trace"), Some(&trace));
}

#[tokio::test]
async fn an_entry_bson_cannot_hold_does_not_take_its_batch_with_it() {
    let server = FakeMongo::start();
    let mut bad = entry("bad");
    bad.info.meta.insert("nul\0key", json!(1));

    let err = retried(&server)
        .log_batch(vec![entry("a"), bad, entry("b")])
        .await
        .unwrap_err();

    assert_rejected(&err, 1);
    assert_eq!(server.state().messages(), ["a", "b"]);
}

#[tokio::test]
async fn an_entry_the_server_rejects_does_not_take_its_batch_with_it() {
    let server = FakeMongo::start();
    server.state().reject.insert("bad".into(), 121);

    let err = retried(&server)
        .log_batch(entries(&["a", "bad", "b"]))
        .await
        .unwrap_err();

    assert_rejected(&err, 1);
    assert_eq!(server.state().messages(), ["a", "b"]);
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
        .build()
        .unwrap();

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
    let mut transport = builder(&server).create_indexes(false).build().unwrap();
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
async fn an_entry_that_fails_in_passing_is_retried_beside_a_rejected_one() {
    let server = FakeMongo::start();
    server.state().reject.insert("bad".into(), 121);
    let conflict = (112, "write conflict".into());
    server.state().reject_once.insert("b".into(), conflict);

    let err = retried(&server)
        .log_batch(entries(&["a", "b", "bad"]))
        .await
        .unwrap_err();

    assert_rejected(&err, 2);
    assert_eq!(server.state().messages(), ["a", "b"]);
}

#[tokio::test]
async fn an_entry_refused_by_the_applications_unique_index_is_not_taken_for_stored() {
    let server = FakeMongo::start();
    let text = "E11000 duplicate key error collection: db.logs index: request_1 dup key: { }";
    let duplicate = (11000, text.into());
    server.state().reject_once.insert("b".into(), duplicate);

    let err = transport(&server)
        .log_batch(entries(&["a", "b"]))
        .await
        .unwrap_err();

    assert_rejected(&err, 1);
}

#[tokio::test]
async fn only_a_refusal_that_a_repeat_would_meet_again_is_permanent() {
    let unauthorized = 13;
    let not_primary = 10107;
    let unknown = 123_456;
    for (code, permanent) in [(unauthorized, true), (not_primary, false), (unknown, false)] {
        let server = FakeMongo::start();
        server.state().faults.push_back(Fault::Command(code));
        let err = transport(&server).log(entry("a")).await.unwrap_err();
        assert_eq!(err.is_permanent(), permanent, "{err}");
    }
}

#[tokio::test]
async fn an_ingest_with_an_unstorable_entry_sends_nothing() {
    let server = FakeMongo::start();
    let transport = transport(&server);
    let bad = LogInfo::new("info", "bad").with_meta("nul\0key", 1);
    let batch = vec![LogInfo::new("info", "a"), bad];

    for ingest in [
        transport.ingest_handle(),
        transport.idempotent_ingest_handle(),
    ] {
        let err = ingest.ingest(batch.clone()).await.unwrap_err();
        assert_rejected(&err, 1);
    }
    assert!(server.state().docs.is_empty());
}

#[tokio::test]
async fn an_idempotent_ingest_can_be_repeated_on_any_collection() {
    for clustered in [false, true] {
        let server = FakeMongo::start();
        server.state().clustered = clustered;
        let ingest = transport(&server).idempotent_ingest_handle();
        let batch = vec![LogInfo::new("info", "a")];

        ingest.ingest(batch.clone()).await.unwrap();
        ingest.ingest(batch).await.unwrap();

        assert_eq!(server.state().messages(), ["a"]);
    }
}

#[tokio::test]
async fn an_idempotent_ingest_cut_off_part_way_can_be_repeated() {
    let server = FakeMongo::start();
    server.state().faults.push_back(Fault::StoreThenHangUp(1));
    let ingest = transport(&server).idempotent_ingest_handle();
    let batch = vec![LogInfo::new("info", "a"), LogInfo::new("info", "b")];

    ingest.ingest(batch.clone()).await.unwrap_err();
    ingest.ingest(batch).await.unwrap();

    assert_eq!(server.state().messages(), ["a", "b"]);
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

    assert!(err.is_permanent(), "{err}");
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
    let mut transport = builder(&server).text_index(true).build().unwrap();
    transport.ensure_indexes().await.unwrap();
    let mut rust = entry("compiled");
    rust.info.meta.insert("language", json!("rust"));

    transport.log(rust).await.unwrap();

    let text = doc! { "message": "text" };
    assert!(server.state().index_requests.contains(&text));
}

#[tokio::test]
async fn an_expiry_is_set_on_the_timestamp_index_alone() {
    let server = FakeMongo::start();
    let week = Duration::from_secs(7 * 24 * 60 * 60);
    let transport = builder(&server).expire_after(week).build().unwrap();

    transport.ensure_indexes().await.unwrap();

    let state = server.state();
    let expiries: Vec<_> = state
        .indexes
        .iter()
        .map(|index| index.get_i32("expireAfterSeconds").ok())
        .collect();
    assert_eq!(expiries, [Some(604_800), None]);
}

#[tokio::test]
async fn a_client_of_the_applications_is_used_as_it_is() {
    let server = FakeMongo::start();
    let client = Client::with_uri_str(&server.uri).await.unwrap();

    MongoDBTransport::builder_with_client(client, "db", "logs")
        .build()
        .unwrap()
        .log(entry("a"))
        .await
        .unwrap();

    assert_eq!(server.state().messages(), ["a"]);
}

/// Accepts whatever it is given.
struct Accept;

impl DynIngestHandle for Accept {
    fn ingest<'s>(
        &'s self,
        _: Vec<LogInfo>,
    ) -> Pin<Box<dyn Future<Output = TransportResult<()>> + Send + 's>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn a_large_move_is_deleted_in_chunks() {
    let server = FakeMongo::start();
    let time = DateTime::now();
    server.state().docs = (0..20_001)
        .map(|id| doc! { "_id": id, "timestamp": time, "level": "info", "message": "m" })
        .collect();

    let (source, token) = transport(&server)
        .consume_handle()
        .query_consuming(&LogQuery::all())
        .unwrap();
    let receipt = pipe_to_ingest(source, &Accept, 1000).await.unwrap();
    let deleted = token.delete_consumed(receipt).await.unwrap();

    assert_eq!(deleted, 20_001);
    assert!(server.state().docs.is_empty());
    assert_eq!(server.state().delete_sizes, [10_000, 10_000, 1]);
}

#[tokio::test]
async fn a_move_of_part_of_each_entry_is_refused() {
    let server = FakeMongo::start();
    let query = LogQuery::all().fields(vec!["message"]);

    let refused = transport(&server).consume_handle().query_consuming(&query);

    assert!(refused.err().unwrap().is_permanent());
}
