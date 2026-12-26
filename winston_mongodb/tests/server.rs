//! What the stub in `support` takes for granted, asked of real servers: the
//! oldest and the newest line these tests know.
//!
//! `cargo test -p winston_mongodb --features container-tests`, with a running
//! Docker daemon.
#![cfg(feature = "container-tests")]

use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicIsize, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use futures::TryStreamExt;
use serde_json::{json, Value};
use testcontainers_modules::{
    mongo::Mongo,
    testcontainers::{runners::AsyncRunner, ContainerAsync, ImageExt},
};
use winston_mongodb::{
    mongodb::{
        bson::{doc, Document},
        Client, Collection, Database,
    },
    MongoDBTransport, MongoDBTransportBuilder, RejectedEntries,
};
use winston_transport::{
    proxy::pipe_to_ingest, record_filter::field, FormattedEntry, Ingestible, LogInfo, LogQuery,
    Queryable, Retry, Transport, TransportError,
};

const VERSIONS: [&str; 2] = ["5.0.6", "7"];

struct Server {
    _container: ContainerAsync<Mongo>,
    version: &'static str,
    port: u16,
    uri: String,
    client: Client,
}

impl Server {
    async fn start(version: &'static str) -> Self {
        Self::with(version, &[], "").await
    }

    /// A replica set of one.
    async fn replica_set(version: &'static str) -> Self {
        let server = Self::with(version, &["--replSet", "rs"], "").await;
        let member = doc! { "_id": 0, "host": "127.0.0.1:27017" };
        let config = doc! { "_id": "rs", "members": [member] };
        server.admin(doc! { "replSetInitiate": config }).await;
        let admin = server.client.database("admin");
        let started = Instant::now();
        loop {
            let hello = admin.run_command(doc! { "hello": 1 }).await.unwrap();
            if hello.get_bool("isWritablePrimary").unwrap() {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "{version}: no primary"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        server
    }

    /// `login` is `user:password@`, of a root user to create.
    async fn with(version: &'static str, args: &[&str], login: &str) -> Self {
        let mut image = Mongo::default()
            .with_tag(version)
            .with_cmd(args.iter().copied());
        if let Some((user, password)) = login.trim_end_matches('@').split_once(':') {
            image = image
                .with_env_var("MONGO_INITDB_ROOT_USERNAME", user)
                .with_env_var("MONGO_INITDB_ROOT_PASSWORD", password);
        }
        let container = image.start().await.expect("start MongoDB");
        let port = container.get_host_port_ipv4(27017).await.unwrap();
        let uri = format!("mongodb://{login}127.0.0.1:{port}/?directConnection=true");
        let client = Client::with_uri_str(&uri).await.unwrap();
        // With a root user the image starts the server twice.
        let started = Instant::now();
        while let Err(e) = client
            .database("admin")
            .run_command(doc! { "ping": 1 })
            .await
        {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "{version}: {e}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Self {
            _container: container,
            version,
            port,
            uri,
            client,
        }
    }

    fn db(&self) -> Database {
        self.client.database("db")
    }

    fn logs(&self) -> Collection<Document> {
        self.db().collection("logs")
    }

    fn builder(&self) -> MongoDBTransportBuilder {
        MongoDBTransport::builder(&self.uri, "db", "logs")
    }

    fn transport(&self) -> MongoDBTransport {
        self.builder().build().unwrap()
    }

    async fn admin(&self, command: Document) {
        let admin = self.client.database("admin");
        admin.run_command(command).await.unwrap();
    }

    async fn messages(&self) -> Vec<String> {
        let docs: Vec<Document> = self
            .logs()
            .find(doc! {})
            .sort(doc! { "message": 1 })
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        docs.iter()
            .map(|doc| doc.get_str("message").unwrap().to_owned())
            .collect()
    }
}

fn info(message: &str) -> LogInfo {
    LogInfo::new("info", message)
}

fn entry(info: LogInfo) -> FormattedEntry {
    FormattedEntry::new(info, None)
}

fn entries(messages: &[&str]) -> Vec<FormattedEntry> {
    messages.iter().map(|m| entry(info(m))).collect()
}

async fn read(transport: &MongoDBTransport, query: &LogQuery) -> Vec<LogInfo> {
    let mut source = transport.query_handle().query(query).unwrap();
    let mut entries = Vec::new();
    while let Some(entry) = source.next_dyn().await.unwrap() {
        entries.push(entry);
    }
    entries
}

fn rejected(error: &TransportError) -> Vec<(usize, &str)> {
    let error = error
        .downcast_ref::<RejectedEntries>()
        .unwrap_or_else(|| panic!("not a rejection: {error}"));
    let entries = error.rejected.iter();
    entries.map(|e| (e.index, e.reason.as_str())).collect()
}

async fn ships_twice_and_stores_once(server: &Server, collection: &str) {
    let transport = MongoDBTransport::builder(&server.uri, "db", collection)
        .build()
        .unwrap();
    let ingest = transport.idempotent_ingest_handle();
    for batch in [vec![info("a")], vec![info("a"), info("b")]] {
        ingest
            .ingest(batch)
            .await
            .unwrap_or_else(|e| panic!("{} {collection}: {e}", server.version));
    }
    let stored = server.db().collection::<Document>(collection);
    assert_eq!(stored.count_documents(doc! {}).await.unwrap(), 2);
}

#[tokio::test]
async fn a_duplicate_id_is_recognized_on_every_kind_of_collection() {
    for version in VERSIONS {
        let server = Server::start(version).await;
        let french = doc! { "locale": "fr" };
        let clustered = doc! { "key": { "_id": 1 }, "unique": true };
        let db = server.db();
        ships_twice_and_stores_once(&server, "plain").await;

        db.run_command(doc! { "create": "collated", "collation": &french })
            .await
            .unwrap();
        ships_twice_and_stores_once(&server, "collated").await;

        // Clustered collections came with 5.3.
        if version != "5.0.6" {
            db.run_command(doc! { "create": "clustered", "clusteredIndex": &clustered })
                .await
                .unwrap();
            ships_twice_and_stores_once(&server, "clustered").await;
            db.run_command(doc! {
                "create": "both", "clusteredIndex": &clustered, "collation": &french,
            })
            .await
            .unwrap();
            ships_twice_and_stores_once(&server, "both").await;
        }
    }
}

#[tokio::test]
async fn a_replica_set_recognizes_a_duplicate_id_and_keeps_entries_apart() {
    for version in VERSIONS {
        let server = Server::replica_set(version).await;

        let mut retried = Retry::new(server.transport(), Duration::from_secs(30));
        retried.log_batch(entries(&["hit", "hit"])).await.unwrap();

        assert_eq!(server.messages().await, ["hit", "hit"], "{version}");
        ships_twice_and_stores_once(&server, "shipped").await;
    }
}

#[tokio::test]
async fn an_applications_unique_index_rejects_an_entry() {
    for version in VERSIONS {
        let server = Server::start(version).await;
        let index = doc! { "key": { "request": 1 }, "name": "request_1", "unique": true };
        server
            .db()
            .run_command(doc! { "createIndexes": "logs", "indexes": [index] })
            .await
            .unwrap();
        let request = |message| entry(info(message).with_meta("request", 7));

        let batch = vec![request("a"), request("b")];
        let err = server.transport().log_batch(batch).await.unwrap_err();

        assert_eq!(rejected(&err)[0].0, 1, "{version}: {err}");
        assert_eq!(server.messages().await, ["a"]);
    }
}

/// Passes bytes to and from the server, and drops the reply to each of the first
/// `cuts` inserts along with the connection.
fn losing_replies(server: u16, cuts: isize) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let cuts = Arc::new(AtomicIsize::new(cuts));
    thread::spawn(move || {
        for client in listener.incoming() {
            let (mut client, cuts) = (client.unwrap(), Arc::clone(&cuts));
            let mut server = TcpStream::connect(("127.0.0.1", server)).unwrap();
            thread::spawn(move || {
                while let Some(request) = message(&mut client) {
                    server.write_all(&request).unwrap();
                    let Some(reply) = message(&mut server) else {
                        return;
                    };
                    let is_insert = request.windows(7).any(|w| w == b"insert\0");
                    if is_insert && cuts.fetch_sub(1, Ordering::Relaxed) > 0 {
                        return;
                    }
                    if client.write_all(&reply).is_err() {
                        return;
                    }
                }
            });
        }
    });
    port
}

fn message(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let mut length = [0; 4];
    stream.read_exact(&mut length).ok()?;
    let mut message = vec![0; i32::from_le_bytes(length) as usize];
    message[..4].copy_from_slice(&length);
    stream.read_exact(&mut message[4..]).ok()?;
    Some(message)
}

#[tokio::test]
async fn a_batch_whose_answer_is_lost_is_stored_once() {
    for version in VERSIONS {
        let server = Server::start(version).await;
        let port = losing_replies(server.port, 2);
        // Streamed monitoring sends replies without a request, which the proxy
        // does not follow.
        let uri =
            format!("mongodb://127.0.0.1:{port}/?directConnection=true&serverMonitoringMode=poll");
        let transport = MongoDBTransport::builder(uri, "db", "logs")
            .build()
            .unwrap();

        let mut retried = Retry::new(transport, Duration::from_secs(30));
        retried
            .log_batch(entries(&["a", "b", "hit", "hit"]))
            .await
            .unwrap();

        assert_eq!(
            server.messages().await,
            ["a", "b", "hit", "hit"],
            "{version}"
        );
    }
}

#[tokio::test]
async fn a_batch_reported_with_a_write_concern_error_is_stored_once() {
    for version in VERSIONS {
        let args = ["--setParameter", "enableTestCommands=1"];
        let server = Server::with(version, &args, "").await;
        server
            .admin(doc! {
                "configureFailPoint": "failCommand",
                "mode": { "times": 1 },
                "data": {
                    "failCommands": ["insert"],
                    "writeConcernError": { "code": 64, "errmsg": "waiting timed out" },
                },
            })
            .await;
        let mut transport = server.transport();

        let err = transport.log_batch(entries(&["a", "b"])).await.unwrap_err();
        assert!(!err.is_permanent(), "{version}: {err}");
        assert_eq!(server.messages().await, ["a", "b"]);

        transport.log_batch(entries(&["a", "b"])).await.unwrap();
        assert_eq!(server.messages().await, ["a", "b"], "{version}");
    }
}

#[tokio::test]
async fn equal_entries_are_each_stored_under_a_write_concern_that_cannot_be_met() {
    for version in VERSIONS {
        let server = Server::replica_set(version).await;
        for (collection, w) in [("members", "3"), ("tag", "nosuch")] {
            let uri = format!("{}&w={w}", server.uri);
            let mut transport = MongoDBTransport::builder(uri, "db", collection)
                .build()
                .unwrap();

            for _ in 0..3 {
                let err = transport.log_batch(entries(&["hit"])).await.unwrap_err();
                assert!(err.is_permanent(), "{version} w={w}: {err}");
            }

            let stored = server.db().collection::<Document>(collection);
            let count = stored.count_documents(doc! {}).await.unwrap();
            assert_eq!(count, 3, "{version} w={w}");
        }
    }
}

#[tokio::test]
async fn an_integer_beyond_i64_is_compared_by_value() {
    for version in VERSIONS {
        let server = Server::start(version).await;
        let mut transport = server.transport();
        let numbers = [
            ("b five", json!(5)),
            ("e widest", json!(u64::MAX)),
            ("c i64 max", json!(i64::MAX)),
            ("a negative", json!(-1.5)),
            ("d double", json!(1.5e19)),
        ];
        let batch = numbers
            .iter()
            .map(|(name, n)| entry(info(name).with_meta("n", n.clone())))
            .collect();
        transport.log_batch(batch).await.unwrap();

        let query = LogQuery::all().filter(field("message").eq("e widest"));
        let widest = &read(&transport, &query).await[0];
        assert_eq!(widest.meta.get("n"), Some(&json!(u64::MAX)), "{version}");

        let logs = server.logs();
        let find = |filter| {
            let found = logs.find(filter).sort(doc! { "n": 1 });
            async { found.await.unwrap().try_collect().await.unwrap() }
        };
        let initials = |docs: Vec<Document>| -> String {
            let first = |d: &Document| d.get_str("message").unwrap().chars().next().unwrap();
            docs.iter().map(first).collect()
        };
        assert_eq!(initials(find(doc! {}).await), "abcde", "{version}");
        for (filter, expected) in [
            (doc! { "$gt": i64::MAX }, "de"),
            (doc! { "$gt": 1.5e19 }, "e"),
            (doc! { "$lt": 2.0e19 }, "abcde"),
            (doc! { "$lt": 1.0e19 }, "abc"),
        ] {
            let found = initials(find(doc! { "n": &filter }).await);
            assert_eq!(found, expected, "{version} {filter}");
        }

        let filter = field("n").eq(u64::MAX) | field("n").gt(i64::MAX);
        let found = read(&transport, &LogQuery::all().filter(filter)).await;
        assert_eq!(found.len(), 2, "{version}");
    }
}

#[tokio::test]
async fn a_failed_validation_rejects_one_entry() {
    for version in VERSIONS {
        let server = Server::start(version).await;
        let validator = doc! { "message": { "$ne": "bad" } };
        server
            .db()
            .run_command(doc! { "create": "logs", "validator": validator })
            .await
            .unwrap();

        let batch = entries(&["a", "bad", "b"]);
        let err = server.transport().log_batch(batch).await.unwrap_err();

        let rejected = rejected(&err);
        assert_eq!(rejected.len(), 1, "{version}: {err}");
        assert_eq!(rejected[0].0, 1);
        assert!(rejected[0].1.contains("(code 121)"), "{version}: {err}");
        assert_eq!(server.messages().await, ["a", "b"]);
    }
}

#[tokio::test]
async fn a_language_is_refused_by_a_plain_text_index_alone() {
    let with_language = |language: Value| vec![entry(info("a").with_meta("language", language))];
    for version in VERSIONS {
        for (plain, own) in [(true, false), (false, true), (false, false)] {
            let server = Server::start(version).await;
            if plain {
                let index = doc! { "key": { "message": "text" }, "name": "message_text" };
                server
                    .db()
                    .run_command(doc! { "createIndexes": "logs", "indexes": [index] })
                    .await
                    .unwrap();
            }
            let mut transport = server.builder().text_index(own).build().unwrap();
            transport.ensure_indexes().await.unwrap();

            for (language, code) in [(json!("rust"), "17262"), (json!(3), "17261")] {
                let written = transport.log_batch(with_language(language)).await;
                if plain {
                    let err = written.unwrap_err();
                    let reason = rejected(&err)[0].1;
                    assert!(reason.contains(code), "{version}: {reason}");
                } else {
                    written.unwrap_or_else(|e| panic!("{version} own={own}: {e}"));
                }
            }
            if own {
                let reserved = info("a").with_meta("winston_text_language", "rust");
                let err = transport.log_batch(vec![entry(reserved)]).await;
                let err = err.unwrap_err();
                assert!(rejected(&err)[0].1.contains("17262"), "{version}: {err}");
            }
        }
    }
}

#[tokio::test]
async fn an_index_that_cannot_be_created_leaves_logging_alone() {
    for version in VERSIONS {
        let server = Server::start(version).await;
        let index = doc! { "key": { "other": "text" }, "name": "other_text" };
        server
            .db()
            .run_command(doc! { "createIndexes": "logs", "indexes": [index] })
            .await
            .unwrap();
        let mut transport = server.builder().text_index(true).build().unwrap();

        transport.ensure_indexes().await.unwrap_err();
        transport.log_batch(entries(&["a"])).await.unwrap();

        let names = server.logs().list_index_names().await.unwrap();
        for name in ["timestamp_1", "level_1_timestamp_1"] {
            assert!(names.iter().any(|n| n == name), "{version}: {names:?}");
        }
    }
}

#[tokio::test]
async fn a_user_that_may_only_insert_can_log() {
    for version in VERSIONS {
        let server = Server::with(version, &[], "root:toor@").await;
        let insert = doc! {
            "resource": { "db": "db", "collection": "logs" }, "actions": ["insert"],
        };
        let db = server.db();
        db.run_command(doc! { "createRole": "writer", "privileges": [insert], "roles": [] })
            .await
            .unwrap();
        db.run_command(doc! { "createUser": "app", "pwd": "hunter2", "roles": ["writer"] })
            .await
            .unwrap();
        let connect = |password| {
            let port = server.port;
            let uri = format!("mongodb://app:{password}@127.0.0.1:{port}/db?directConnection=true");
            MongoDBTransport::builder(uri, "db", "logs")
                .build()
                .unwrap()
        };

        let mut transport = connect("hunter2");
        let refused = transport.ensure_indexes().await.unwrap_err();
        assert!(refused.is_permanent(), "{version}: {refused}");
        transport.log_batch(entries(&["a"])).await.unwrap();
        transport.log_batch(entries(&["b"])).await.unwrap();
        assert_eq!(server.messages().await, ["a", "b"]);

        let mut stranger = connect("swordfish");
        let err = stranger.log_batch(entries(&["c"])).await.unwrap_err();
        assert!(err.is_permanent(), "{version}: {err}");
        assert!(!format!("{err} {err:?}").contains("swordfish"), "{err:?}");
    }
}

#[tokio::test]
async fn an_expired_entry_is_deleted() {
    for version in VERSIONS {
        let args = ["--setParameter", "ttlMonitorSleepSecs=1"];
        let server = Server::with(version, &args, "").await;
        let expiring = |seconds| {
            let builder = server.builder().expire_after(Duration::from_secs(seconds));
            builder.build().unwrap()
        };
        let mut transport = expiring(3600);
        transport.ensure_indexes().await.unwrap();
        let old = info("old").with_meta("timestamp", "2020-01-01T00:00:00Z");
        let batch = vec![entry(old), entry(info("new"))];
        transport.log_batch(batch).await.unwrap();

        let started = Instant::now();
        while server.messages().await != ["new"] {
            let waited = started.elapsed();
            assert!(waited < Duration::from_secs(30), "{version}: never deleted");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        expiring(3600).ensure_indexes().await.unwrap();
        for other in [expiring(7200), server.transport()] {
            let err = other.ensure_indexes().await.unwrap_err();
            assert!(
                err.to_string().contains("Error code 85"),
                "{version}: {err}"
            );
        }

        server.logs().drop().await.unwrap();
        server.transport().ensure_indexes().await.unwrap();
        let err = expiring(3600).ensure_indexes().await.unwrap_err();
        assert!(
            err.to_string().contains("Error code 85"),
            "{version}: {err}"
        );
    }
}

#[tokio::test]
async fn unusual_keys_are_stored_as_they_are() {
    for version in VERSIONS {
        for key in ["$set", "a.b", ""] {
            let server = Server::start(version).await;
            let mut transport = server.transport();
            let batch = vec![entry(info("a").with_meta(key, 1)), entry(info("b"))];
            transport
                .log_batch(batch)
                .await
                .unwrap_or_else(|e| panic!("{version} {key:?}: {e}"));
            let read = read(&transport, &LogQuery::all()).await;
            let a = read.iter().find(|e| e.message == "a").unwrap();
            assert_eq!(a.meta.get(key), Some(&json!(1)), "{version} {key:?}");
        }
    }
}

#[tokio::test]
async fn a_nested_reference_is_stored_as_it_is() {
    for version in VERSIONS {
        for reference in [
            json!({ "$ref": "users", "$id": 7 }),
            json!({ "$ref": "schema.json" }),
            json!({ "$id": 7 }),
        ] {
            let server = Server::start(version).await;
            let mut transport = server.transport();
            let with_reference = info("a").with_meta("link", reference.clone());
            transport
                .log_batch(vec![entry(with_reference), entry(info("b"))])
                .await
                .unwrap_or_else(|e| panic!("{version} {reference}: {e}"));
            let read = read(&transport, &LogQuery::all()).await;
            let a = read.iter().find(|e| e.message == "a").unwrap();
            assert_eq!(a.meta.get("link"), Some(&reference), "{version}");
        }
    }
}

#[tokio::test]
async fn the_largest_and_the_deepest_entry_are_accepted() {
    for version in VERSIONS {
        let server = Server::start(version).await;
        let mut transport = server.transport();
        let nested = (0..99).fold(json!(1), |inner, _| json!([inner]));
        let too_deep = json!([nested.clone()]);
        let long = |bytes| Value::from("x".repeat(bytes));
        const LIMIT: usize = 16 * 1024 * 1024;

        let batch = vec![
            entry(info("deep").with_meta("n", nested)),
            entry(info("too deep").with_meta("n", too_deep)),
            entry(info("large").with_meta("n", long(LIMIT - 200))),
            entry(info("too large").with_meta("n", long(LIMIT))),
            entry(info("plain")),
        ];
        let err = transport.log_batch(batch).await.unwrap_err();

        let indexes: Vec<_> = rejected(&err).iter().map(|r| r.0).collect();
        assert_eq!(indexes, [1, 3], "{version}: {err}");
        assert_eq!(server.messages().await, ["deep", "large", "plain"]);
    }
}

#[tokio::test]
async fn the_default_sort_reads_the_timestamp_index() {
    for version in VERSIONS {
        let server = Server::start(version).await;
        let mut transport = server.transport();
        transport.ensure_indexes().await.unwrap();
        transport.log_batch(entries(&["a", "b"])).await.unwrap();

        let find = doc! { "find": "logs", "sort": { "timestamp": -1 } };
        let plan = server
            .db()
            .run_command(doc! { "explain": find, "verbosity": "queryPlanner" })
            .await
            .unwrap();
        let plan = plan.get_document("queryPlanner").unwrap();
        let plan = plan.get_document("winningPlan").unwrap().to_string();

        assert!(plan.contains("timestamp_1"), "{version}: {plan}");
        assert!(!plan.contains("\"SORT\""), "{version}: {plan}");
    }
}

#[tokio::test]
async fn a_full_chunk_of_long_ids_is_deleted_in_time() {
    for version in VERSIONS {
        let server = Server::start(version).await;
        let transport = server.transport();
        transport.ensure_indexes().await.unwrap();
        let batch = (0..10_000).map(|n| info(&format!("entry {n}"))).collect();
        let ingest = transport.idempotent_ingest_handle();
        ingest.ingest(batch).await.unwrap();

        let handle = transport.consume_handle();
        let (source, token) = handle.query_consuming(&LogQuery::all()).unwrap();
        let archive = MongoDBTransport::builder(&server.uri, "db", "archive");
        let archive = archive.build().unwrap().ingest_handle();
        let receipt = pipe_to_ingest(source, &*archive, 5000).await.unwrap();
        assert_eq!(token.delete_consumed(receipt).await.unwrap(), 10_000);

        assert!(server.messages().await.is_empty());
    }
}

#[tokio::test]
async fn a_limit_or_start_beyond_i64_is_applied() {
    // More than the server's first batch of 101, which is all a negative limit returns.
    const STORED: usize = 150;
    for version in VERSIONS {
        let server = Server::start(version).await;
        let mut transport = server.transport();
        transport.log_batch(entries(&["a"; STORED])).await.unwrap();

        for limit in [usize::MAX, 1 << 63, (1 << 63) + 10] {
            let query = LogQuery::all().limit(limit);
            let found = read(&transport, &query).await.len();
            assert_eq!(found, STORED, "{version}: limit {limit}");
        }
        let past_one = LogQuery::all().start(1).limit(usize::MAX);
        let found = read(&transport, &past_one).await.len();
        assert_eq!(found, STORED - 1, "{version}");
        let past_all = LogQuery::all().start(1 << 63).limit(5);
        assert!(read(&transport, &past_all).await.is_empty(), "{version}");
    }
}
