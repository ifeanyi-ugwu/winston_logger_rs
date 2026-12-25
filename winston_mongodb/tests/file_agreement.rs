//! One [`LogQuery`] returns the same entries from a file and from MongoDB.
//!
//! `cargo test -p winston_mongodb --features container-tests`, or point
//! `WINSTON_MONGODB_TEST_URI` at a running server.
#![cfg(feature = "container-tests")]

use std::{collections::BTreeMap, env};

use chrono::{DateTime, TimeZone, Utc};
use serde_json::{json, Value};
use testcontainers_modules::{mongo::Mongo, testcontainers::runners::AsyncRunner};
use winston_file::FileTransport;
use winston_mongodb::MongoDBTransport;
use winston_transport::{
    record_filter::{field, Pattern},
    DynQueryHandle, Ingestible, LogInfo, LogQuery, Order, Queryable,
};

type Entry = (String, String, BTreeMap<String, Value>);

fn second(n: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, n).unwrap()
}

/// Written in time order, which a file takes its line order to be.
fn entries() -> Vec<LogInfo> {
    (0..12)
        .map(|n| {
            let level = ["info", "warn", "error"][n as usize % 3];
            let mut entry = LogInfo::new(level, format!("request {n}"));
            entry
                .meta
                .insert("timestamp", json!(second(n).to_rfc3339()));
            entry.meta.insert("n", json!(n));
            if n % 2 == 0 {
                entry.meta.insert("user", json!("ada"));
            }
            entry
        })
        .collect()
}

async fn read(handle: &dyn DynQueryHandle, query: &LogQuery) -> Vec<Entry> {
    let mut source = handle.query(query).expect("query");
    let mut entries = Vec::new();
    while let Some(entry) = source.next_dyn().await.expect("read") {
        let meta = entry
            .meta
            .into_iter()
            .filter(|(key, _)| key != "_id")
            .map(|(key, value)| (key.into_owned(), value))
            .collect();
        entries.push((entry.level, entry.message, meta));
    }
    entries
}

fn queries() -> Vec<LogQuery> {
    let filters = [
        None,
        Some(field("user").eq("ada")),
        // Not something MongoDB runs, so it is applied to what comes back.
        Some(field("message").regex(Pattern::new("request [1-8]$").unwrap())),
    ];
    let windows = [None, Some((second(2), second(9)))];
    let projections: [&[&str]; 4] = [&[], &["message"], &["level", "user"], &["Level", "n"]];

    let mut queries = Vec::new();
    for order in [Order::Ascending, Order::Descending] {
        for start in [None, Some(3)] {
            for limit in [None, Some(0), Some(4)] {
                for filter in &filters {
                    for window in &windows {
                        for fields in projections {
                            let mut query = LogQuery::all().order(order.clone());
                            query.start = start;
                            query.limit = limit;
                            query.filter = filter.clone();
                            query.from = window.map(|(from, _)| from);
                            query.until = window.map(|(_, until)| until);
                            queries.push(query.fields(fields.to_vec()));
                        }
                    }
                }
            }
        }
    }
    queries.push(LogQuery::all().levels(vec!["warn", "error"]));
    queries.push(LogQuery::all().search_term("request 1").unwrap());
    queries
}

#[tokio::test]
async fn a_query_reads_the_same_from_a_file_and_from_mongodb() {
    let container;
    let uri = match env::var("WINSTON_MONGODB_TEST_URI") {
        Ok(uri) => uri,
        Err(_) => {
            container = Mongo::default().start().await.expect("start MongoDB");
            let port = container.get_host_port_ipv4(27017).await.unwrap();
            format!("mongodb://127.0.0.1:{port}/?directConnection=true")
        }
    };
    let path = env::temp_dir().join(format!("winston_agreement_{}.log", std::process::id()));
    let _ = std::fs::remove_file(&path);

    let file = FileTransport::builder().filename(&path).build();
    let database = "winston_mongodb_test_db";
    mongodb::Client::with_uri_str(&uri)
        .await
        .unwrap()
        .database(database)
        .collection::<mongodb::bson::Document>("file_agreement")
        .drop()
        .await
        .unwrap();
    let mongo = MongoDBTransport::builder(uri, database, "file_agreement").build();

    file.ingest_handle().ingest(entries()).await.unwrap();
    mongo.ingest_handle().ingest(entries()).await.unwrap();
    let (file, mongo) = (file.query_handle(), mongo.query_handle());

    for query in queries() {
        assert_eq!(
            read(&*file, &query).await,
            read(&*mongo, &query).await,
            "{query:?}"
        );
    }
    let _ = std::fs::remove_file(&path);
}
