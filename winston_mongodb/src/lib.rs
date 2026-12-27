#![doc = include_str!("../README.md")]

mod backend;
mod connection;
mod document;
mod insert;
mod query;
#[cfg(all(test, feature = "container-tests"))]
mod test_support;

use std::{
    fmt,
    future::Future,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

pub use backend::MongoBackend;
use chrono::{DateTime, Utc};
use connection::{Connection, Source};
use insert::Batch;
pub use insert::{RejectedEntries, RejectedEntry};
use logform::{FormattedEntry, LogInfo};
pub use mongodb;
use mongodb::{
    bson::{doc, oid::ObjectId, Bson},
    Client,
};
use query::refused;
pub use query::{MongoDBConsumeToken, MongoDBQueryHandle, MongoDBSource};
use tokio::{runtime::Handle, sync::OnceCell};
use winston_transport::content_id;
use winston_transport::{
    DynIngestHandle, DynQueryHandle, Ingestible, Medium, Queryable, Transport, TransportResult,
};

/// Where to store entries. Its `Debug` output leaves the connection string out,
/// since that can hold a password.
#[derive(Clone)]
pub struct MongoDBOptions {
    /// A `mongodb://` or `mongodb+srv://` URI. It is read by the first operation that
    /// needs the server, so an invalid one is a permanent error from that operation
    /// and not from building the transport. Percent-encode reserved characters in the
    /// user name, password and options. `serverSelectionTimeoutMS` here replaces the
    /// 5 s default.
    pub connection_string: String,
    /// The database that holds the collection.
    pub database: String,
    /// The collection entries are written to and read from. Give them one of their
    /// own: reading a document that has no date `timestamp` is an error, and so is
    /// reading one without `level` or `message` in a query that names no `fields`.
    pub collection: String,
}

impl fmt::Debug for MongoDBOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MongoDBOptions")
            .field("connection_string", &"<redacted>")
            .field("database", &self.database)
            .field("collection", &self.collection)
            .finish()
    }
}

/// Stores each entry as a document. The entry's meta is flattened beside
/// `timestamp`, `level` and `message`.
///
/// The first write connects. A failed attempt is not remembered, and the next
/// write tries again. The handles from [`query_handle`](Queryable::query_handle)
/// and the other handle methods share the transport's client.
///
/// Entries that queue up during a write go out together, up to 64 in one
/// `insert_many`. A write that gets no answer within the
/// [write timeout](MongoDBTransportBuilder::write_timeout) fails.
///
/// # Errors
///
/// Wrap the transport in [`Retry`](winston_transport::Retry) to ride out an
/// outage. A failed write can have stored part of its batch, so the transport
/// remembers the `_id`s of the last batch that failed. The same batch, written
/// again within the [retry window](MongoDBTransportBuilder::retry_window) and
/// with no other batch in between, then stores only what is missing.
///
/// An entry MongoDB cannot store does not fail the others in its batch. They are
/// stored, and the write returns a permanent [`RejectedEntries`].
///
/// Do not repeat a batch after a permanent error, since the repeat counts as new
/// entries. The others beside a rejected entry are stored, and so is a whole
/// batch whose write concern the server cannot meet.
///
/// # Indexes
///
/// After its first successful write the transport asks, in the background, for
/// an index on `timestamp` and one on `level` and `timestamp`. It asks once. A
/// failure does not affect logging and is neither reported nor retried, and a
/// short-lived process can exit before the request is made. Call
/// [`ensure_indexes`](Self::ensure_indexes) to wait for them and see an error.
pub struct MongoDBTransport {
    connection: Arc<Connection>,
    create_indexes: bool,
    retry_window: Duration,
    unconfirmed: Option<Unconfirmed>,
}

/// The identity of a batch that was sent and not confirmed.
struct Unconfirmed {
    /// Tells a repeat of the batch from another one.
    contents: Vec<String>,
    ids: Vec<ObjectId>,
    at: DateTime<Utc>,
    first_attempt: Instant,
}

impl MongoDBTransport {
    /// A transport with the default settings: a 10 s
    /// [write timeout](MongoDBTransportBuilder::write_timeout), a 60 s
    /// [retry window](MongoDBTransportBuilder::retry_window), automatic
    /// [indexes](Self#indexes), no expiry and no text index. Use
    /// [`builder`](Self::builder) to change them.
    ///
    /// It does not fail and does not connect. Call it inside the tokio runtime that is
    /// to run the driver. A transport made outside one needs a tokio runtime current
    /// wherever an operation is polled, and fails with a permanent error without it.
    pub fn new(options: MongoDBOptions) -> Self {
        Self::builder(
            options.connection_string,
            options.database,
            options.collection,
        )
        .finish()
    }

    /// Starts a builder for a transport that opens its own client from
    /// `connection_string`. Use [`builder_with_client`](Self::builder_with_client) for
    /// a client you already have.
    ///
    /// Nothing is read or connected here. See
    /// [`MongoDBOptions::connection_string`] for when the string is read.
    pub fn builder(
        connection_string: impl Into<String>,
        database: impl Into<String>,
        collection: impl Into<String>,
    ) -> MongoDBTransportBuilder {
        let source = Source::Uri {
            uri: connection_string.into(),
            opened: OnceCell::new(),
        };
        MongoDBTransportBuilder::new(source, database.into(), collection.into())
    }

    /// Uses a client the application already has, with its own pool, TLS and
    /// timeout settings. [`mongodb`] is re-exported to build one of the matching
    /// version.
    pub fn builder_with_client(
        client: Client,
        database: impl Into<String>,
        collection: impl Into<String>,
    ) -> MongoDBTransportBuilder {
        MongoDBTransportBuilder::new(Source::Client(client), database.into(), collection.into())
    }

    /// Creates the [indexes](Self#indexes) and waits for them. An existing index
    /// is left alone. Every index is attempted, and the first error is returned.
    ///
    /// Building an index over a large collection takes as long as the server
    /// needs, and no timeout applies.
    pub async fn ensure_indexes(&self) -> TransportResult<()> {
        self.connection.ensure_indexes().await
    }

    /// The query handle with [`query_consuming`](MongoDBQueryHandle::query_consuming),
    /// for moving entries out of MongoDB.
    pub fn consume_handle(&self) -> MongoDBQueryHandle {
        MongoDBQueryHandle {
            connection: Arc::clone(&self.connection),
        }
    }

    /// Like [`ingest_handle`](Ingestible::ingest_handle), but each document has
    /// the entry's [`content_id`] as its `_id`. Ingesting an entry again then
    /// stores nothing, so shipping a source again after a crash does not
    /// duplicate it.
    ///
    /// Documents from this handle have a string `_id` and those from other
    /// writes an `ObjectId`. The two do not deduplicate against each other.
    pub fn idempotent_ingest_handle(&self) -> Box<dyn DynIngestHandle> {
        Box::new(MongoDBIngestHandle {
            connection: Arc::clone(&self.connection),
            idempotent: true,
        })
    }
}

/// Settings for a [`MongoDBTransport`], from [`MongoDBTransport::builder`] or
/// [`MongoDBTransport::builder_with_client`]. Every setting is optional.
pub struct MongoDBTransportBuilder {
    connection: Connection,
    create_indexes: bool,
    retry_window: Duration,
}

impl MongoDBTransportBuilder {
    fn new(source: Source, database: String, collection: String) -> Self {
        Self {
            connection: Connection {
                source,
                database,
                collection,
                write_timeout: Duration::from_secs(10),
                expire_after: None,
                text_index: false,
                runtime: None,
            },
            create_indexes: true,
            retry_window: Duration::from_secs(60),
        }
    }

    /// The longest one insert or delete may take, connecting included. 10 s by
    /// default.
    ///
    /// Within it, a transport opened from a connection string looks for a usable
    /// server for 5 s, unless the string sets `serverSelectionTimeoutMS`.
    ///
    /// Leave room for the largest batch on the slowest link. A batch that takes
    /// longer than this fails on every attempt and may never complete.
    pub fn write_timeout(mut self, timeout: Duration) -> Self {
        self.connection.write_timeout = timeout;
        self
    }

    /// How long after its first attempt a failed batch, written again, counts as
    /// a retry and not as new entries. 60 s by default.
    ///
    /// Make it at least the limit of the [`Retry`](winston_transport::Retry)
    /// around the transport plus the [write timeout](Self::write_timeout). A
    /// retry after the window can store entries twice.
    ///
    /// The transport cannot tell a retry from new entries that are equal in
    /// level, message and meta. If `Retry` gives up on a batch and an equal one
    /// is logged next, within the window, the two are stored once. A `timestamp`
    /// in the meta keeps entries apart.
    pub fn retry_window(mut self, window: Duration) -> Self {
        self.retry_window = window;
        self
    }

    /// Has MongoDB delete each document this long after its `timestamp`, in
    /// whole seconds. Entries are kept forever by default.
    ///
    /// The `timestamp` is the entry's own where it has one, so old entries that
    /// are ingested expire by their original time.
    ///
    /// The setting is part of the index on `timestamp` and has no effect until
    /// that index exists. Writes through an ingest handle do not create it. Call
    /// [`ensure_indexes`](MongoDBTransport::ensure_indexes) if those are the only
    /// writes, or if [`create_indexes`](Self::create_indexes) is off.
    ///
    /// If the collection already has that index with another setting, the
    /// server refuses the change and
    /// [`ensure_indexes`](MongoDBTransport::ensure_indexes) returns its error. Drop the
    /// index or change it with `collMod`.
    ///
    /// [`build`](Self::build) refuses less than 1 s, which the server would take
    /// for 0, and more than the server's limit of 2,147,483,647 s.
    pub fn expire_after(mut self, age: Duration) -> Self {
        self.connection.expire_after = Some(age);
        self
    }

    /// Also creates a text index on `message`, for `$text` searches of your own.
    /// Off by default: no query of this crate uses it, and it makes every write
    /// more expensive.
    ///
    /// MongoDB allows one text index per collection and refuses this one beside
    /// another.
    ///
    /// The index reads a document's language from the key
    /// `winston_text_language`. An entry with metadata of that name is rejected
    /// (code 17262) unless the value is a language MongoDB knows.
    pub fn text_index(mut self, create: bool) -> Self {
        self.connection.text_index = create;
        self
    }

    /// Whether the transport creates its [indexes](MongoDBTransport#indexes) by
    /// itself. On by default. [`ensure_indexes`](MongoDBTransport::ensure_indexes)
    /// works either way.
    pub fn create_indexes(mut self, create: bool) -> Self {
        self.create_indexes = create;
        self
    }

    /// Call this inside the tokio runtime that is to run the driver. The
    /// transport and its handles then work from any executor.
    ///
    /// Fails if [`expire_after`](Self::expire_after) is out of range. The
    /// connection string is read by the first write, which fails if it is not
    /// valid. An `@` in an option has to be written `%40`.
    pub fn build(self) -> TransportResult<MongoDBTransport> {
        let applicable = Duration::from_secs(1)..=MAX_EXPIRY;
        if let Some(age) = self.connection.expire_after {
            if !applicable.contains(&age) {
                return Err(refused(format!(
                    "expire_after must be from 1 s to {} s, not {age:?}",
                    MAX_EXPIRY.as_secs()
                )));
            }
        }
        Ok(self.finish())
    }

    fn finish(mut self) -> MongoDBTransport {
        self.connection.runtime = Handle::try_current().ok();
        MongoDBTransport {
            connection: Arc::new(self.connection),
            create_indexes: self.create_indexes,
            retry_window: self.retry_window,
            unconfirmed: None,
        }
    }
}

/// The server's limit for `expireAfterSeconds`.
const MAX_EXPIRY: Duration = Duration::from_secs(i32::MAX as u64);

impl Transport for MongoDBTransport {
    const MEDIUM: Medium = Medium::Remote;
    const BATCHED: bool = true;

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        self.log_batch(vec![entry]).await
    }

    async fn log_batch(&mut self, entries: Vec<FormattedEntry>) -> TransportResult<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let contents: Vec<_> = entries.iter().map(|e| content_id(&e.info)).collect();
        // Content alone cannot be the `_id`: two entries may be equal.
        let is_retry = self.unconfirmed.as_ref().is_some_and(|u| {
            u.contents == contents && u.first_attempt.elapsed() < self.retry_window
        });
        if !is_retry {
            self.unconfirmed = Some(Unconfirmed {
                ids: contents.iter().map(|_| ObjectId::new()).collect(),
                at: Utc::now(),
                first_attempt: Instant::now(),
                contents,
            });
        }
        let identity = self.unconfirmed.as_ref().expect("set above");
        let batch = Batch::new(
            entries
                .into_iter()
                .zip(&identity.ids)
                .map(|(entry, id)| document::to_document((*id).into(), entry.info, identity.at)),
        );
        let connection = Arc::clone(&self.connection);
        let written = connection
            .run_write(async { batch.insert(&connection.collection().await?).await })
            .await;
        // `Retry` does not repeat a permanent error, so an equal batch after one
        // is new, even if the server stored this one.
        let settled = match &written {
            Ok(()) => true,
            Err(error) => error.is_permanent(),
        };
        if settled {
            self.unconfirmed = None;
        }
        written?;

        if std::mem::take(&mut self.create_indexes) {
            let runtime = connection.handle()?;
            runtime.spawn(async move { connection.ensure_indexes().await });
        }
        Ok(())
    }
}

impl Queryable for MongoDBTransport {
    fn query_handle(&self) -> Box<dyn DynQueryHandle> {
        Box::new(self.consume_handle())
    }
}

impl Ingestible for MongoDBTransport {
    fn ingest_handle(&self) -> Box<dyn DynIngestHandle> {
        Box::new(MongoDBIngestHandle {
            connection: Arc::clone(&self.connection),
            idempotent: false,
        })
    }
}

/// Stores batches produced elsewhere, one `insert_many` per batch.
///
/// A batch holding an entry that has no BSON form is refused whole with a
/// permanent [`RejectedEntries`], before anything is sent. Any other error can
/// leave part of the batch stored. Repeating it is safe through the
/// [idempotent](MongoDBTransport::idempotent_ingest_handle) handle; the plain
/// one stores that part again.
pub struct MongoDBIngestHandle {
    connection: Arc<Connection>,
    idempotent: bool,
}

impl DynIngestHandle for MongoDBIngestHandle {
    fn ingest<'s>(
        &'s self,
        logs: Vec<LogInfo>,
    ) -> Pin<Box<dyn Future<Output = TransportResult<()>> + Send + 's>> {
        Box::pin(async move {
            if logs.is_empty() {
                return Ok(());
            }
            let batch = Batch::new(logs.into_iter().map(|info| {
                let id = if self.idempotent {
                    Bson::String(content_id(&info))
                } else {
                    Bson::ObjectId(ObjectId::new())
                };
                document::to_document(id, info, Utc::now())
            }))
            .check()?;
            self.connection
                .run_write(async { batch.insert(&self.connection.collection().await?).await })
                .await
        })
    }
}

/// The spawner type [`tokio_spawner`] returns, accepted by `Logger::new_with_spawner`.
pub type TokioSpawner =
    Arc<dyn Fn(Pin<Box<dyn Future<Output = ()> + Send + 'static>>) + Send + Sync>;

/// Returns a spawner for `Logger::new_with_spawner` that runs the Logger's
/// workers as tasks on the *current* tokio runtime.
///
/// A `MongoDBTransport` works with any spawner. This one saves the thread per
/// transport that the Logger starts by default. A transport that blocks, such
/// as a file, then blocks a thread of the runtime.
///
/// Must be called from inside a tokio runtime, and panics otherwise.
pub fn tokio_spawner() -> TokioSpawner {
    let handle = tokio::runtime::Handle::current();
    Arc::new(move |fut| {
        handle.spawn(fut);
    })
}

#[cfg(test)]
mod default_tests {
    use super::*;

    /// The README's quickstart retries for 30 s, and its last attempt may start
    /// one write timeout after that.
    #[test]
    fn the_retry_window_outlasts_a_retry_of_half_a_minute() {
        let builder = MongoDBTransport::builder("mongodb://localhost", "db", "logs");
        let retry_limit = Duration::from_secs(30);
        assert!(builder.retry_window >= retry_limit + builder.connection.write_timeout);
    }
}

// Gated behind `container-tests`: these spin up a real MongoDB via
// testcontainers, so a normal `cargo test` neither compiles the testcontainers
// dependency nor pulls the Docker image. Run with:
//   cargo test -p winston_mongodb --features container-tests
//
// Requires a running Docker daemon. The first run on a machine pulls the
// `mongo:5.0.6` image — a one-time cost of tens of seconds — after which Docker
// caches it and runs take a couple of seconds. Point the suite at an external
// server via `WINSTON_MONGODB_TEST_URI` to skip the container entirely.
#[cfg(all(test, feature = "container-tests"))]
mod tests {
    use super::*;
    use crate::test_support::*;
    use mongodb::{
        bson::{doc, Document},
        Collection,
    };
    use whatwg_streams::{CountQueuingStrategy, WritableStream};
    use winston_streams::TransportSink;
    use winston_transport::proxy::pipe_to_ingest;
    use winston_transport::LogQuery;

    #[tokio::test]
    async fn writes_through_writable_stream() {
        let (_mongo, uri) = mongo_setup().await;

        let options = MongoDBOptions {
            connection_string: uri.clone(),
            database: "winston_mongodb_test_db".to_string(),
            collection: "logs".to_string(),
        };

        let transport = MongoDBTransport::new(options.clone());
        let stream = WritableStream::builder(TransportSink(transport))
            .strategy(CountQueuingStrategy::new(8))
            .spawn(|fut| {
                tokio::spawn(fut);
            });

        let writer = stream.get_writer();
        writer
            .write(fe("info", "writes_through_writable_stream"))
            .await
            .expect("write");
        writer.close().await.expect("close");

        let client = Client::with_uri_str(&options.connection_string)
            .await
            .unwrap();
        let coll: Collection<Document> = client
            .database(&options.database)
            .collection(&options.collection);
        let filter = doc! { "message": "writes_through_writable_stream" };
        let result = coll.find_one(filter.clone()).await.unwrap();
        assert!(result.is_some());

        coll.delete_one(filter).await.unwrap();
    }

    #[tokio::test]
    async fn an_entry_with_its_own_timestamp_reads_back() {
        let (_mongo, uri) = mongo_setup().await;
        let transport = MongoDBTransport::builder(uri, "winston_mongodb_test_db", "logs_timestamp")
            .build()
            .unwrap();
        let mut entry = LogInfo::new("info", "stamped");
        entry
            .meta
            .insert("timestamp", serde_json::json!("2020-01-01T00:00:00+00:00"));

        transport
            .ingest_handle()
            .ingest(vec![entry])
            .await
            .expect("ingest");
        let mut source = transport
            .query_handle()
            .query(&LogQuery::all())
            .expect("query");
        let read = source.next_dyn().await.expect("read").expect("an entry");

        assert_eq!(read.message, "stamped");
        assert_eq!(
            read.meta.get("timestamp"),
            Some(&serde_json::json!("2020-01-01T00:00:00+00:00"))
        );
    }

    #[tokio::test]
    async fn an_entry_read_back_can_be_ingested_again() {
        let (_mongo, uri) = mongo_setup().await;
        let database = "winston_mongodb_test_db";
        let transport = |name: &str| {
            MongoDBTransport::builder(uri.clone(), database, name)
                .build()
                .unwrap()
        };
        let client = Client::with_uri_str(&uri).await.unwrap();
        let collection = |name: &str| client.database(database).collection::<Document>(name);
        for name in [
            "logs_again_generated",
            "logs_again_content",
            "logs_again_plain",
            "logs_again_idem",
        ] {
            collection(name).drop().await.unwrap();
        }

        // One source per kind of `_id` a stored document can have.
        transport("logs_again_generated")
            .ingest_handle()
            .ingest(vec![LogInfo::new("info", "generated id")])
            .await
            .expect("ingest");
        transport("logs_again_content")
            .idempotent_ingest_handle()
            .ingest(vec![LogInfo::new("info", "content id")])
            .await
            .expect("ingest");
        let mut entries = Vec::new();
        for name in ["logs_again_generated", "logs_again_content"] {
            let mut read = transport(name)
                .query_handle()
                .query(&LogQuery::all().fields(vec!["_id", "level", "message", "timestamp"]))
                .expect("query");
            entries.push(read.next_dyn().await.expect("read").expect("an entry"));
        }

        for (name, ingest) in [
            (
                "logs_again_plain",
                transport("logs_again_plain").ingest_handle(),
            ),
            (
                "logs_again_idem",
                transport("logs_again_idem").idempotent_ingest_handle(),
            ),
        ] {
            ingest
                .ingest(entries.clone())
                .await
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            for entry in &entries {
                let stored = collection(name)
                    .find_one(doc! { "message": &entry.message })
                    .await
                    .unwrap()
                    .expect("stored");
                assert!(stored.get("meta__id").is_some(), "{name}: {stored}");
                let id = stored.get("_id").expect("an id");
                assert!(
                    matches!(id, Bson::ObjectId(_) | Bson::String(_)),
                    "{name}: {stored}"
                );
            }
        }
    }

    #[tokio::test]
    async fn an_entry_copied_and_then_moved_is_stored_once() {
        let (_mongo, uri) = mongo_setup().await;
        let database = "winston_mongodb_test_db";
        let transport = |name: &str| {
            MongoDBTransport::builder(uri.clone(), database, name)
                .build()
                .unwrap()
        };
        let client = Client::with_uri_str(&uri).await.unwrap();
        let collection = |name: &str| client.database(database).collection::<Document>(name);
        for name in ["logs_move_source", "logs_move_target"] {
            collection(name).drop().await.unwrap();
        }

        let source = transport("logs_move_source");
        source
            .ingest_handle()
            .ingest(vec![LogInfo::new("info", "once")])
            .await
            .expect("ingest");
        let handle = source.consume_handle();
        let target = transport("logs_move_target").idempotent_ingest_handle();

        let copy = handle.query(&LogQuery::all()).expect("query");
        let _ = pipe_to_ingest(copy, &*target, 8).await.expect("copy");
        let (moved, token) = handle.query_consuming(&LogQuery::all()).unwrap();
        let receipt = pipe_to_ingest(moved, &*target, 8).await.expect("move");
        token.delete_consumed(receipt).await.expect("delete");

        let stored = collection("logs_move_target")
            .count_documents(doc! {})
            .await
            .unwrap();
        assert_eq!(stored, 1);
    }

    /// Verifies `ingest_handle`: extract a handle, ingest a batch, confirm
    /// the entries land in the collection. The legacy `Proxy::ingest`
    /// equivalent: out-of-band batch acceptance from another transport.
    #[tokio::test]
    async fn ingest_handle_inserts_batch() {
        let (_mongo, uri) = mongo_setup().await;

        let options = MongoDBOptions {
            connection_string: uri.clone(),
            database: "winston_mongodb_test_db".to_string(),
            collection: "logs_ingest".to_string(),
        };

        let client = Client::with_uri_str(&options.connection_string)
            .await
            .unwrap();
        let coll: Collection<Document> = client
            .database(&options.database)
            .collection(&options.collection);
        coll.delete_many(doc! { "message": { "$regex": "^ingest_handle_inserts" } })
            .await
            .unwrap();

        let transport = MongoDBTransport::new(options.clone());
        let handle = transport.ingest_handle();

        handle
            .ingest(vec![
                LogInfo::new("info", "ingest_handle_inserts a"),
                LogInfo::new("warn", "ingest_handle_inserts b"),
            ])
            .await
            .expect("ingest");

        use futures::TryStreamExt;
        let mut cursor = coll
            .find(doc! { "message": { "$regex": "^ingest_handle_inserts" } })
            .await
            .unwrap();
        let mut found = Vec::new();
        while let Some(doc) = cursor.try_next().await.unwrap() {
            found.push(doc.get_str("message").unwrap().to_owned());
        }
        found.sort();
        assert_eq!(
            found,
            vec![
                "ingest_handle_inserts a".to_string(),
                "ingest_handle_inserts b".to_string(),
            ]
        );

        coll.delete_many(doc! { "message": { "$regex": "^ingest_handle_inserts" } })
            .await
            .unwrap();
    }

    /// Verifies idempotent ingest: ingesting the same batch twice via
    /// `idempotent_ingest_handle` leaves the collection with one copy of each
    /// entry (the second insert collides on the `content_id` `_id` and is
    /// swallowed). This is the target half of exactly-once-ish proxying.
    #[tokio::test]
    async fn idempotent_ingest_dedups_on_resend() {
        let (_mongo, uri) = mongo_setup().await;

        let options = MongoDBOptions {
            connection_string: uri.clone(),
            database: "winston_mongodb_test_db".to_string(),
            collection: "logs_idem".to_string(),
        };

        let client = Client::with_uri_str(&options.connection_string)
            .await
            .unwrap();
        let coll: Collection<Document> = client
            .database(&options.database)
            .collection(&options.collection);
        coll.delete_many(doc! { "message": { "$regex": "^idem_test" } })
            .await
            .unwrap();

        let transport = MongoDBTransport::new(options.clone());
        let handle = transport.idempotent_ingest_handle();

        let batch = vec![
            LogInfo::new("info", "idem_test a"),
            LogInfo::new("warn", "idem_test b"),
            LogInfo::new("info", "idem_test c"),
        ];

        handle.ingest(batch.clone()).await.expect("first ingest");
        // Re-send the exact same batch — must be a no-op, not a triplicate.
        handle.ingest(batch.clone()).await.expect("second ingest");
        // ...and a third time for good measure.
        handle.ingest(batch).await.expect("third ingest");

        use futures::TryStreamExt;
        let mut cursor = coll
            .find(doc! { "message": { "$regex": "^idem_test" } })
            .await
            .unwrap();
        let mut count = 0usize;
        while cursor.try_next().await.unwrap().is_some() {
            count += 1;
        }
        assert_eq!(
            count, 3,
            "re-sends must not duplicate; expected 3, got {count}"
        );

        coll.delete_many(doc! { "message": { "$regex": "^idem_test" } })
            .await
            .unwrap();
    }
}
