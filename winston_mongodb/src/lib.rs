//! MongoDB transport for winston.
//!
//! # Runtime requirement
//!
//! The `mongodb` driver runs on tokio. Build the transport inside a tokio
//! runtime with its I/O and time drivers enabled. The transport remembers that
//! runtime, so the Logger needs no particular spawner. A transport built outside
//! one uses the runtime it is called in, and where there is none, every call
//! returns a permanent error.
//!
//! The runtime has to keep running while the Logger does. On a current-thread
//! runtime, use `flush_async` and `close_async`: the blocking `flush` and `close`
//! hold the one thread the driver needs.

mod backend;
mod connection;
mod document;

use crate::connection::{Connection, Source};
pub use backend::MongoBackend;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use logform::{FormattedEntry, LogInfo};
pub use mongodb;
use mongodb::{
    bson::doc,
    bson::Bson,
    bson::Document,
    bson::RawDocumentBuf,
    bson::{self},
    options::FindOptions,
    Client, Collection,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap, fmt, future::Future, pin::Pin, sync::Arc, sync::Mutex, time::Duration,
};
use tokio::{runtime::Handle, sync::OnceCell};
use winston_transport::{
    content_id, record_filter::Filter, DrainReceipt, DynIngestHandle, DynQueryHandle,
    DynQuerySource, EntryView, Ingestible, LogQuery, Medium, Order, QuerySource, Queryable,
    Transport, TransportError, TransportResult,
};

#[derive(Debug, Serialize, Deserialize)]
struct LogDocument {
    #[serde(with = "bson::serde_helpers::chrono_datetime_as_bson_datetime")]
    timestamp: DateTime<Utc>,
    level: String,
    message: String,
    #[serde(flatten)]
    meta: HashMap<String, serde_json::Value>,
}

impl LogDocument {
    fn from_entry(info: LogInfo) -> Self {
        let document::Fields {
            timestamp,
            level,
            message,
            meta,
        } = document::to_fields(info, Utc::now());
        Self {
            timestamp,
            level,
            message,
            meta,
        }
    }
}

/// Like [`LogDocument`] but with an explicit string `_id` — used by the
/// idempotent ingest path, where `_id` is the entry's `content_id`. Inserting
/// the same logical entry twice then collides on `_id` and is a no-op.
#[derive(Debug, Serialize)]
struct LogDocumentWithId {
    #[serde(rename = "_id")]
    id: String,
    #[serde(with = "bson::serde_helpers::chrono_datetime_as_bson_datetime")]
    timestamp: DateTime<Utc>,
    level: String,
    message: String,
    #[serde(flatten)]
    meta: HashMap<String, serde_json::Value>,
}

/// Where to store entries. Its `Debug` output leaves the connection string out,
/// since that can hold a password.
#[derive(Clone)]
pub struct MongoDBOptions {
    pub connection_string: String,
    pub database: String,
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
/// Entries that queue up during a write go out as one `insert_many`. A write
/// that gets no answer within the
/// [write timeout](MongoDBTransportBuilder::write_timeout) fails.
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
}

impl MongoDBTransport {
    pub fn new(options: MongoDBOptions) -> Self {
        Self::builder(
            options.connection_string,
            options.database,
            options.collection,
        )
        .build()
    }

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

pub struct MongoDBTransportBuilder {
    connection: Connection,
    create_indexes: bool,
}

impl MongoDBTransportBuilder {
    fn new(source: Source, database: String, collection: String) -> Self {
        Self {
            connection: Connection {
                source,
                database,
                collection,
                write_timeout: Duration::from_secs(10),
                text_index: false,
                runtime: None,
            },
            create_indexes: true,
        }
    }

    /// The longest one insert or delete may take, connecting included. 10 s by
    /// default.
    ///
    /// Within it, a transport opened from a connection string looks for a usable
    /// server for 5 s, unless the string sets `serverSelectionTimeoutMS`.
    pub fn write_timeout(mut self, timeout: Duration) -> Self {
        self.connection.write_timeout = timeout;
        self
    }

    /// Also creates a text index on `message`, for `$text` searches of your own.
    /// Off by default: no query of this crate uses it, and it makes every write
    /// more expensive.
    ///
    /// MongoDB allows one text index per collection and refuses this one beside
    /// another.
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
    pub fn build(mut self) -> MongoDBTransport {
        self.connection.runtime = Handle::try_current().ok();
        MongoDBTransport {
            connection: Arc::new(self.connection),
            create_indexes: self.create_indexes,
        }
    }
}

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
        let docs: Vec<LogDocument> = entries
            .into_iter()
            .map(|entry| LogDocument::from_entry(entry.info))
            .collect();
        let connection = Arc::clone(&self.connection);
        connection
            .run_write(async {
                let collection = connection.collection().await?;
                collection
                    .insert_many(docs)
                    .await
                    .map_err(TransportError::other)?;
                Ok(())
            })
            .await?;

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
/// When `idempotent`, documents are keyed on `content_id` as `_id` and
/// duplicate-key errors on re-insert are swallowed (the doc is already
/// there). Otherwise it's a plain `insert_many` with auto-generated `_id`s.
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
            self.connection
                .run_write(async {
                    if self.idempotent {
                        let collection: Collection<LogDocumentWithId> =
                            self.connection.collection().await?;
                        let docs: Vec<LogDocumentWithId> = logs
                            .into_iter()
                            .map(|info| {
                                let id = content_id(&info);
                                let LogDocument {
                                    timestamp,
                                    level,
                                    message,
                                    meta,
                                } = LogDocument::from_entry(info);
                                LogDocumentWithId {
                                    id,
                                    timestamp,
                                    level,
                                    message,
                                    meta,
                                }
                            })
                            .collect();
                        match collection
                            .insert_many(docs)
                            .with_options(
                                mongodb::options::InsertManyOptions::builder()
                                    .ordered(false)
                                    .build(),
                            )
                            .await
                        {
                            Ok(_) => Ok(()),
                            // With `ordered: false`, a batch that's entirely (or
                            // partly) already-present comes back as a write error
                            // whose entries are all duplicate-key (code 11000); the
                            // new docs still got inserted. Treat that as success —
                            // that's the whole point of idempotent ingest. Any
                            // other write error (or a write-concern error) is real.
                            Err(e) if is_all_duplicate_key(&e) => Ok(()),
                            Err(e) => Err(TransportError::other(e)),
                        }
                    } else {
                        let collection: Collection<LogDocument> =
                            self.connection.collection().await?;
                        let docs: Vec<LogDocument> =
                            logs.into_iter().map(LogDocument::from_entry).collect();
                        collection
                            .insert_many(docs)
                            .await
                            .map_err(TransportError::other)?;
                        Ok(())
                    }
                })
                .await
        })
    }
}

/// `true` iff `e` is an `insert_many` failure whose every write error is a
/// duplicate-key error (MongoDB code 11000) and there's no write-concern
/// error — i.e. nothing went wrong except "some of these were already there."
fn is_all_duplicate_key(e: &mongodb::error::Error) -> bool {
    use mongodb::error::ErrorKind;
    match *e.kind {
        ErrorKind::InsertMany(ref ime) => {
            ime.write_concern_error.is_none()
                && ime
                    .write_errors
                    .as_ref()
                    .map(|errs| !errs.is_empty() && errs.iter().all(|w| w.code == 11000))
                    .unwrap_or(false)
        }
        _ => false,
    }
}

/// Reads entries back. It outlives the transport, which the Logger consumes.
///
/// Reading has no timeout beyond the one for finding a server.
pub struct MongoDBQueryHandle {
    connection: Arc<Connection>,
}

impl DynQueryHandle for MongoDBQueryHandle {
    fn query(&self, options: &LogQuery) -> TransportResult<Box<dyn DynQuerySource>> {
        Ok(Box::new(MongoDBSource {
            connection: Arc::clone(&self.connection),
            query: options.clone(),
            selection: None,
        }))
    }
}

impl MongoDBQueryHandle {
    /// Destructive query: like [`DynQueryHandle::query`], but records the
    /// `_id` of every document emitted so they can be deleted afterward.
    ///
    /// Returns the source plus a [`MongoDBConsumeToken`]. Drain the source
    /// fully, then call [`MongoDBConsumeToken::delete_consumed`] to remove
    /// exactly the documents that were read. Documents inserted after the
    /// cursor opened, or skipped by `start`/`limit`, are untouched. This is
    /// the precise way to "move" logs out of MongoDB into another transport.
    ///
    /// If you delete before the source is fully drained, only the documents
    /// emitted so far are removed.
    pub fn query_consuming(
        &self,
        options: &LogQuery,
    ) -> (Box<dyn DynQuerySource>, MongoDBConsumeToken) {
        let consumed: Arc<Mutex<Vec<Bson>>> = Arc::new(Mutex::new(Vec::new()));
        let source = MongoDBConsumingSource {
            source: MongoDBSource {
                connection: Arc::clone(&self.connection),
                query: options.clone(),
                selection: None,
            },
            consumed: Arc::clone(&consumed),
        };
        let token = MongoDBConsumeToken {
            connection: Arc::clone(&self.connection),
            consumed,
        };
        (Box::new(source), token)
    }
}

fn refused(reason: impl Into<String>) -> TransportError {
    TransportError::permanent(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        reason.into(),
    ))
}

/// Companion to [`MongoDBQueryHandle::query_consuming`]. Holds the `_id`s of
/// every document the paired source emitted; [`Self::delete_consumed`]
/// removes exactly those documents.
pub struct MongoDBConsumeToken {
    connection: Arc<Connection>,
    consumed: Arc<Mutex<Vec<Bson>>>,
}

impl MongoDBConsumeToken {
    /// Delete the documents the paired source emitted. Returns the count
    /// actually deleted.
    ///
    /// Requires the [`DrainReceipt`] of the drain that shipped this source's
    /// data: the return value of `pipe_to_ingest`, or
    /// `FanOutStats::into_drain_receipt()` for the fan-out case. The receipt is
    /// consumed.
    ///
    /// As a sanity check, the receipt's `entries_shipped()` must equal the
    /// number of documents this source emitted; a mismatch (usually a receipt
    /// from a *different* drain) is rejected without touching the database.
    /// This isn't airtight, since two equal-sized drains would pass, but it
    /// catches the common mistake.
    ///
    /// If the source emitted nothing, this is `Ok(0)` without hitting the
    /// server (and the receipt's count must be 0 too).
    pub async fn delete_consumed(self, receipt: DrainReceipt) -> TransportResult<u64> {
        let ids = std::mem::take(&mut *self.consumed.lock().unwrap());
        if receipt.entries_shipped() != ids.len() {
            return Err(refused(format!(
                "delete_consumed: receipt reports {} shipped but this source \
                 emitted {} — did you pass a receipt from a different drain?",
                receipt.entries_shipped(),
                ids.len(),
            )));
        }
        if ids.is_empty() {
            return Ok(0);
        }
        self.connection
            .run_write(async {
                let collection = self.connection.collection::<Document>().await?;
                let filter = doc! { "_id": { "$in": ids } };
                let result = collection.delete_many(filter).await;
                Ok(result.map_err(TransportError::other)?.deleted_count)
            })
            .await
    }
}

/// The documents a query selects, read one at a time. Where MongoDB cannot
/// apply the whole query, the rest of the filter, then `start`, `limit` and
/// `fields`, are applied here.
struct Selection {
    cursor: mongodb::Cursor<RawDocumentBuf>,
    residual: Option<Filter>,
    skip: usize,
    remaining: usize,
    fields: Vec<String>,
}

impl Selection {
    async fn open(connection: &Connection, query: &LogQuery) -> TransportResult<Self> {
        let collection: Collection<RawDocumentBuf> = connection.collection().await?;

        let (filter, residual) = build_filter(query);
        let mut find = build_find_options(query);
        let mut skip = 0;
        // Enforced here too: a limit of 0 is no limit to MongoDB.
        let remaining = query.limit.unwrap_or(usize::MAX);
        if residual.is_some() {
            find.skip = None;
            find.limit = None;
            find.projection = None;
            skip = query.start.unwrap_or(0);
        }
        let cursor = collection
            .find(filter)
            .with_options(find)
            .await
            .map_err(TransportError::other)?;

        Ok(Self {
            cursor,
            residual,
            skip,
            remaining,
            fields: query.fields.clone(),
        })
    }

    /// The next entry, with the `_id` of its document.
    async fn next(&mut self) -> TransportResult<Option<(Option<Bson>, LogInfo)>> {
        while self.remaining > 0 {
            let Some(raw) = self.cursor.next().await else {
                break;
            };
            let raw = raw.map_err(TransportError::other)?;
            let mut entry = document::to_entry(&raw, !self.fields.is_empty())?;
            // `_id` is MongoDB's, not part of the entry. `fields` can ask for it.
            let id_in_meta = entry.meta.remove("_id");
            if let Some(residual) = &self.residual {
                if !residual.matches(&EntryView(&entry)) {
                    continue;
                }
            }
            if self.skip > 0 {
                self.skip -= 1;
                continue;
            }
            self.remaining -= 1;
            if let Some(id) = id_in_meta.filter(|_| self.fields.iter().any(|f| f == "_id")) {
                entry.meta.insert("_id", id);
            }
            if !self.fields.is_empty() {
                apply_field_projection(&mut entry, &self.fields);
            }
            let id = raw.get("_id").map_err(TransportError::other)?;
            let id = id
                .map(|id| Bson::try_from(id.to_raw_bson()))
                .transpose()
                .map_err(TransportError::other)?;
            return Ok(Some((id, entry)));
        }
        Ok(None)
    }
}

/// The entries a query selects. The first `next` opens the cursor.
pub struct MongoDBSource {
    connection: Arc<Connection>,
    query: LogQuery,
    selection: Option<Selection>,
}

impl MongoDBSource {
    async fn advance(&mut self) -> TransportResult<Option<(Option<Bson>, LogInfo)>> {
        let Self {
            connection,
            query,
            selection,
        } = self;
        connection
            .run(async {
                if selection.is_none() {
                    *selection = Some(Selection::open(connection, query).await?);
                }
                selection.as_mut().expect("set above").next().await
            })
            .await
    }
}

impl QuerySource for MongoDBSource {
    async fn next(&mut self) -> TransportResult<Option<LogInfo>> {
        Ok(self.advance().await?.map(|(_, entry)| entry))
    }
}

/// Records the `_id` of each document it emits.
struct MongoDBConsumingSource {
    source: MongoDBSource,
    consumed: Arc<Mutex<Vec<Bson>>>,
}

impl QuerySource for MongoDBConsumingSource {
    async fn next(&mut self) -> TransportResult<Option<LogInfo>> {
        let Some((id, entry)) = self.source.advance().await? else {
            return Ok(None);
        };
        self.consumed.lock().unwrap().extend(id);
        Ok(Some(entry))
    }
}

/// The query MongoDB runs, and what is left to check on each entry.
fn build_filter(query: &LogQuery) -> (Document, Option<Filter>) {
    let mut filter_parts = Vec::new();

    let mut timestamp_filter = Document::new();
    if let Some(from) = query.from {
        timestamp_filter.insert("$gte", from);
    }
    if let Some(until) = query.until {
        timestamp_filter.insert("$lte", until);
    }
    if !timestamp_filter.is_empty() {
        filter_parts.push(doc! { "timestamp": timestamp_filter });
    }

    let plan = query.predicate().plan(&MongoBackend);
    filter_parts.extend(plan.pushed);

    let filter = if filter_parts.len() > 1 {
        doc! { "$and": filter_parts }
    } else {
        filter_parts.pop().unwrap_or_default()
    };
    (filter, plan.residual)
}

fn build_find_options(query: &LogQuery) -> FindOptions {
    let mut options = FindOptions::default();

    if let Some(start) = query.start {
        options.skip = Some(start as u64);
    }
    if let Some(limit) = query.limit {
        options.limit = Some(limit as i64);
    }

    let sort_direction = match query.order {
        Order::Ascending => 1,
        Order::Descending => -1,
    };
    options.sort = Some(doc! { "timestamp": sort_direction });

    if !query.fields.is_empty() {
        let mut projection = Document::new();
        projection.insert("timestamp", 1);
        for field in query.fields.iter() {
            projection.insert(field, 1);
        }
        options.projection = Some(projection);
    }

    options
}

fn apply_field_projection(log_info: &mut LogInfo, fields: &[String]) {
    let normalized: std::collections::HashSet<&String> = fields.iter().collect();
    if !normalized.contains(&"level".to_string()) {
        log_info.level.clear();
    }
    if !normalized.contains(&"message".to_string()) {
        log_info.message.clear();
    }
    log_info
        .meta
        .retain(|k, _| normalized.iter().any(|f| f.as_str() == k));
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
    use mongodb::bson::doc;
    use std::env;
    use testcontainers_modules::{
        mongo::Mongo,
        testcontainers::{runners::AsyncRunner, ContainerAsync},
    };
    use whatwg_streams::{CountQueuingStrategy, ReadableStream, WritableStream};
    use winston_streams::{BoxedQuerySource, TransportSink};
    use winston_transport::proxy::pipe_to_ingest;

    #[derive(Default)]
    struct CaptureIngest(Mutex<Vec<LogInfo>>);

    impl CaptureIngest {
        fn messages(&self) -> Vec<String> {
            let entries = self.0.lock().unwrap();
            entries.iter().map(|entry| entry.message.clone()).collect()
        }
    }

    impl DynIngestHandle for CaptureIngest {
        fn ingest<'s>(
            &'s self,
            logs: Vec<LogInfo>,
        ) -> Pin<Box<dyn Future<Output = TransportResult<()>> + Send + 's>> {
            self.0.lock().unwrap().extend(logs);
            Box::pin(async { Ok(()) })
        }
    }

    fn fe(level: &str, msg: impl Into<String>) -> FormattedEntry {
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
    async fn mongo_setup() -> (Option<ContainerAsync<Mongo>>, String) {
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

        let (_locked, writer) = stream.get_writer().expect("get_writer");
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
        let transport =
            MongoDBTransport::builder(uri, "winston_mongodb_test_db", "logs_timestamp").build();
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
    async fn a_residual_is_applied_before_skip_limit_and_deletion() {
        let (_mongo, uri) = mongo_setup().await;
        let transport =
            MongoDBTransport::builder(uri, "winston_mongodb_test_db", "logs_residual").build();
        let handle = transport.consume_handle();

        async fn messages(mut source: Box<dyn DynQuerySource>) -> Vec<String> {
            let mut messages = Vec::new();
            while let Some(entry) = source.next_dyn().await.expect("read") {
                messages.push(entry.message);
            }
            messages
        }

        let entries = ["a1", "b", "a2", "a3"]
            .into_iter()
            .enumerate()
            .map(|(second, message)| {
                let mut entry = LogInfo::new("info", message);
                let time = format!("2020-01-01T00:00:0{second}+00:00");
                entry.meta.insert("timestamp", serde_json::json!(time));
                entry
            })
            .collect();
        transport
            .ingest_handle()
            .ingest(entries)
            .await
            .expect("ingest");

        // A regex MongoDB is not asked to run.
        let starts_with_a = LogQuery::all().search_term("^a.").unwrap();
        let mut page = starts_with_a.clone();
        page.start = Some(1);
        page.limit = Some(1);
        assert_eq!(messages(handle.query(&page).unwrap()).await, ["a2"]);

        let (source, token) = handle.query_consuming(&starts_with_a);
        let capture = CaptureIngest::default();
        let receipt = pipe_to_ingest(source, &capture, 8).await.expect("move");
        assert_eq!(capture.messages(), ["a1", "a2", "a3"]);
        token.delete_consumed(receipt).await.expect("delete");
        assert_eq!(
            messages(handle.query(&LogQuery::all()).unwrap()).await,
            ["b"]
        );
    }

    #[tokio::test]
    async fn consumed_documents_are_deleted_whatever_their_id() {
        let (_mongo, uri) = mongo_setup().await;
        let transport =
            MongoDBTransport::builder(uri, "winston_mongodb_test_db", "logs_consume_ids").build();
        let handle = transport.consume_handle();
        for (ingest, message) in [
            (transport.ingest_handle(), "generated id"),
            (transport.idempotent_ingest_handle(), "content id"),
        ] {
            ingest
                .ingest(vec![LogInfo::new("info", message)])
                .await
                .expect("ingest");
        }

        let (source, token) = handle.query_consuming(&LogQuery::all());
        let receipt = pipe_to_ingest(source, &CaptureIngest::default(), 8)
            .await
            .expect("move");
        assert_eq!(receipt.entries_shipped(), 2);
        assert_eq!(token.delete_consumed(receipt).await.expect("delete"), 2);
        let mut left = handle.query(&LogQuery::all()).expect("query");
        assert!(left.next_dyn().await.expect("read").is_none());
    }

    #[tokio::test]
    async fn an_entry_read_back_can_be_ingested_again() {
        let (_mongo, uri) = mongo_setup().await;
        let database = "winston_mongodb_test_db";
        let transport = |name: &str| MongoDBTransport::builder(uri.clone(), database, name).build();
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
        let transport = |name: &str| MongoDBTransport::builder(uri.clone(), database, name).build();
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
        let (moved, token) = handle.query_consuming(&LogQuery::all());
        let receipt = pipe_to_ingest(moved, &*target, 8).await.expect("move");
        token.delete_consumed(receipt).await.expect("delete");

        let stored = collection("logs_move_target")
            .count_documents(doc! {})
            .await
            .unwrap();
        assert_eq!(stored, 1);
    }

    #[tokio::test]
    async fn an_id_is_returned_only_when_asked_for() {
        let (_mongo, uri) = mongo_setup().await;
        let transport =
            MongoDBTransport::builder(uri, "winston_mongodb_test_db", "logs_query_id").build();
        transport
            .ingest_handle()
            .ingest(vec![LogInfo::new("info", "identified")])
            .await
            .expect("ingest");
        let handle = transport.consume_handle();
        // A plain filter runs on the server and a regex is applied here.
        let pushed = LogQuery::all();
        let residual = LogQuery::all().search_term("^ident.").unwrap();

        for query in [pushed, residual] {
            let asked = query.clone().fields(vec!["_id"]);
            for (mut source, expected) in [
                (handle.query(&query).expect("query"), false),
                (handle.query_consuming(&query).0, false),
                (handle.query(&asked).expect("query"), true),
            ] {
                let entry = source.next_dyn().await.expect("read").expect("an entry");
                assert_eq!(entry.meta.contains_key("_id"), expected, "{query:?}");
            }
        }
    }

    #[tokio::test]
    async fn query_streams_results() {
        let (_mongo, uri) = mongo_setup().await;

        let options = MongoDBOptions {
            connection_string: uri.clone(),
            database: "winston_mongodb_test_db".to_string(),
            collection: "logs_query".to_string(),
        };

        {
            let client = Client::with_uri_str(&options.connection_string)
                .await
                .unwrap();
            let coll: Collection<Document> = client
                .database(&options.database)
                .collection(&options.collection);
            coll.delete_many(doc! { "message": { "$regex": "^query_streams_results" } })
                .await
                .unwrap();
        }

        let transport = MongoDBTransport::new(options.clone());
        let stream = WritableStream::builder(TransportSink(transport))
            .strategy(CountQueuingStrategy::new(8))
            .spawn(|fut| {
                tokio::spawn(fut);
            });
        let (_locked, writer) = stream.get_writer().expect("get_writer");
        for i in 0..3 {
            writer
                .write(fe("info", format!("query_streams_results {i}")))
                .await
                .expect("write");
        }
        writer.close().await.expect("close");

        // Query via DynQueryHandle → ReadableStream. We just inserted three
        // unique entries above; level filter scopes to "info" (which all
        // three were) and any pre-existing logs in this collection are
        // cleaned out at the start of the test.
        let read_transport = MongoDBTransport::new(options.clone());
        let handle = read_transport.query_handle();
        let mut q = LogQuery::new();
        q.levels = vec!["info".to_string()];
        let source = handle.query(&q).expect("query");
        let read_stream = ReadableStream::builder(BoxedQuerySource(source))
            .strategy(CountQueuingStrategy::new(8))
            .spawn(|fut| {
                tokio::spawn(fut);
            });

        let (_locked_r, reader) = read_stream.get_reader().expect("get_reader");
        let mut collected = Vec::new();
        while let Some(entry) = reader.read().await.expect("read") {
            collected.push(entry);
        }
        assert_eq!(collected.len(), 3);

        let client = Client::with_uri_str(&options.connection_string)
            .await
            .unwrap();
        let coll: Collection<Document> = client
            .database(&options.database)
            .collection(&options.collection);
        coll.delete_many(doc! { "message": { "$regex": "^query_streams_results" } })
            .await
            .unwrap();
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

    /// Verifies `query_consuming` + `delete_consumed`: insert N docs, drain
    /// them through the consuming source, delete exactly those, confirm the
    /// collection no longer holds them — and that a doc inserted *after* the
    /// cursor opened is NOT deleted.
    #[tokio::test]
    async fn query_consuming_then_delete_removes_exactly_consumed() {
        let (_mongo, uri) = mongo_setup().await;

        let options = MongoDBOptions {
            connection_string: uri.clone(),
            database: "winston_mongodb_test_db".to_string(),
            collection: "logs_consume".to_string(),
        };

        let client = Client::with_uri_str(&options.connection_string)
            .await
            .unwrap();
        let coll: Collection<Document> = client
            .database(&options.database)
            .collection(&options.collection);
        coll.delete_many(doc! { "message": { "$regex": "^consume_test" } })
            .await
            .unwrap();

        let transport = MongoDBTransport::new(options.clone());
        let ingest = transport.ingest_handle();
        ingest
            .ingest(vec![
                LogInfo::new("info", "consume_test a"),
                LogInfo::new("info", "consume_test b"),
                LogInfo::new("info", "consume_test c"),
            ])
            .await
            .expect("seed ingest");

        // Open the consuming source over those three and drain it via the
        // real `pipe_to_ingest` into a capture sink — that yields the
        // `DrainReceipt` `delete_consumed` requires.
        let handle = transport.consume_handle();
        let mut q = LogQuery::new();
        q.levels = vec!["info".to_string()];
        // Note: this query matches *all* info docs; we rely on the regex
        // cleanup above to keep the collection scoped to this test's data.
        let (source, token) = handle.query_consuming(&q);

        let capture = CaptureIngest::default();
        let receipt = pipe_to_ingest(source, &capture, 8)
            .await
            .expect("pipe_to_ingest");
        assert_eq!(receipt.entries_shipped(), 3);
        assert_eq!(capture.messages().len(), 3);

        // Insert a fourth doc AFTER the cursor was drained — it must survive
        // the delete because its _id wasn't recorded.
        ingest
            .ingest(vec![LogInfo::new("info", "consume_test d_after")])
            .await
            .expect("post-drain ingest");

        // Delete exactly the consumed docs, authorized by the receipt.
        let deleted = token
            .delete_consumed(receipt)
            .await
            .expect("delete_consumed");
        assert_eq!(deleted, 3, "should delete exactly the 3 consumed docs");

        // The fourth doc should remain.
        use futures::TryStreamExt;
        let mut cursor = coll
            .find(doc! { "message": { "$regex": "^consume_test" } })
            .await
            .unwrap();
        let mut remaining = Vec::new();
        while let Some(d) = cursor.try_next().await.unwrap() {
            remaining.push(d.get_str("message").unwrap().to_owned());
        }
        assert_eq!(remaining, vec!["consume_test d_after".to_string()]);

        coll.delete_many(doc! { "message": { "$regex": "^consume_test" } })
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
