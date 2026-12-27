use std::sync::{Arc, Mutex};

use futures::StreamExt;
use logform::LogInfo;
use mongodb::{
    bson::{doc, Bson, Document, RawDocumentBuf},
    options::FindOptions,
    Collection,
};
use winston_transport::{
    record_filter::Filter, DrainReceipt, DynQueryHandle, DynQuerySource, EntryView, LogQuery,
    Order, QuerySource, TransportError, TransportResult,
};

use crate::connection::Connection;
use crate::insert::driver_error;
use crate::{document, MongoBackend};

/// Reads entries back. It outlives the transport, which the Logger consumes.
///
/// Reading has no timeout beyond the one for finding a server.
pub struct MongoDBQueryHandle {
    pub(crate) connection: Arc<Connection>,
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
    /// exactly the documents that were read. Documents the source did not
    /// emit, such as those skipped by `start`/`limit` or inserted after the
    /// drain, are untouched. A document inserted during the drain can be
    /// emitted, and is then deleted with the rest. This is the precise way to
    /// "move" logs out of MongoDB into another transport.
    ///
    /// If you delete before the source is fully drained, only the documents
    /// emitted so far are removed.
    ///
    /// A query with `fields` is refused: it would ship part of each entry, and
    /// the delete would then remove all of it.
    pub fn query_consuming(
        &self,
        options: &LogQuery,
    ) -> TransportResult<(Box<dyn DynQuerySource>, MongoDBConsumeToken)> {
        if !options.fields.is_empty() {
            return Err(refused(
                "query_consuming: a query with `fields` would delete the fields it did not ship",
            ));
        }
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
        Ok((Box::new(source), token))
    }
}

pub(crate) fn refused(reason: impl Into<String>) -> TransportError {
    TransportError::permanent(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        reason.into(),
    ))
}

/// How many `_id`s one delete names. A command is limited to 16 MB.
const DELETE_CHUNK: usize = 10_000;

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
    /// The documents are deleted 10,000 at a time. An error can leave some of
    /// them in the collection, and the next move ships those again.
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
        let mut deleted = 0;
        for chunk in ids.chunks(DELETE_CHUNK) {
            deleted += self
                .connection
                .run_write(async {
                    let collection = self.connection.collection::<Document>().await?;
                    let filter = doc! { "_id": { "$in": chunk } };
                    let result = collection.delete_many(filter).await;
                    Ok(result.map_err(driver_error)?.deleted_count)
                })
                .await?;
        }
        Ok(deleted)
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
    query: LogQuery,
}

impl Selection {
    async fn open(connection: &Connection, query: &LogQuery) -> TransportResult<Self> {
        let collection: Collection<RawDocumentBuf> = connection.collection().await?;

        let (filter, residual) = build_filter(query);
        let mut find = build_find_options(query);
        let mut skip = 0;
        // Enforced here too: a limit of 0 is no limit to MongoDB, and one beyond
        // `i64` is not sent.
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
            .map_err(driver_error)?;

        Ok(Self {
            cursor,
            residual,
            skip,
            remaining,
            query: query.clone(),
        })
    }

    /// The next entry, with the `_id` of its document.
    async fn next(&mut self) -> TransportResult<Option<(Option<Bson>, LogInfo)>> {
        while self.remaining > 0 {
            let Some(raw) = self.cursor.next().await else {
                break;
            };
            let raw = raw.map_err(driver_error)?;
            let mut entry = document::to_entry(&raw, !self.query.fields.is_empty())?;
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
            if let Some(id) = id_in_meta.filter(|_| self.query.fields.iter().any(|f| f == "_id")) {
                entry.meta.insert("_id", id);
            }
            let entry = self.query.project(entry);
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
        // The driver sends it as an `i64`.
        options.skip = Some((start as u64).min(i64::MAX as u64));
    }
    if let Some(limit) = query.limit {
        options.limit = i64::try_from(limit).ok();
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

#[cfg(test)]
mod default_tests {
    use super::*;

    #[test]
    fn a_limit_or_start_beyond_i64_is_not_sent_as_written() {
        let options = |query| build_find_options(&query);
        assert_eq!(options(LogQuery::all().limit(usize::MAX)).limit, None);
        assert_eq!(options(LogQuery::all().limit(20)).limit, Some(20));
        assert_eq!(
            options(LogQuery::all().start(usize::MAX)).skip,
            Some(i64::MAX as u64)
        );
    }
}

#[cfg(all(test, feature = "container-tests"))]
mod tests {
    use super::*;
    use crate::test_support::*;
    use crate::{MongoDBOptions, MongoDBTransport};
    use mongodb::Client;
    use std::{future::Future, pin::Pin};
    use whatwg_streams::{CountQueuingStrategy, ReadableStream, WritableStream};
    use winston_streams::{BoxedQuerySource, TransportSink};
    use winston_transport::proxy::pipe_to_ingest;
    use winston_transport::{DynIngestHandle, Ingestible, Queryable};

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

    #[tokio::test]
    async fn a_residual_is_applied_before_skip_limit_and_deletion() {
        let (_mongo, uri) = mongo_setup().await;
        let transport = MongoDBTransport::builder(uri, "winston_mongodb_test_db", "logs_residual")
            .build()
            .unwrap();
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

        let (source, token) = handle.query_consuming(&starts_with_a).unwrap();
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
            MongoDBTransport::builder(uri, "winston_mongodb_test_db", "logs_consume_ids")
                .build()
                .unwrap();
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

        let (source, token) = handle.query_consuming(&LogQuery::all()).unwrap();
        let receipt = pipe_to_ingest(source, &CaptureIngest::default(), 8)
            .await
            .expect("move");
        assert_eq!(receipt.entries_shipped(), 2);
        assert_eq!(token.delete_consumed(receipt).await.expect("delete"), 2);
        let mut left = handle.query(&LogQuery::all()).expect("query");
        assert!(left.next_dyn().await.expect("read").is_none());
    }

    #[tokio::test]
    async fn an_id_is_returned_only_when_asked_for() {
        let (_mongo, uri) = mongo_setup().await;
        let transport = MongoDBTransport::builder(uri, "winston_mongodb_test_db", "logs_query_id")
            .build()
            .unwrap();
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
                (handle.query_consuming(&query).expect("query").0, false),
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
        let writer = stream.get_writer();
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

        let reader = read_stream.get_reader();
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
        let (source, token) = handle.query_consuming(&q).unwrap();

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
}
