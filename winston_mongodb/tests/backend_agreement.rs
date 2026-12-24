//! A filter run through [`MongoBackend`] against a real server selects what
//! [`Filter::matches`] selects.
//!
//! `cargo test -p winston_mongodb --features container-tests`, or point
//! `WINSTON_MONGODB_TEST_URI` at a running server.
#![cfg(feature = "container-tests")]

use std::{collections::HashSet, env};

use chrono::{TimeZone, Utc};
use futures::TryStreamExt;
use mongodb::{
    bson::{self, doc, Bson, Document},
    Client, Collection,
};
use proptest::{
    prelude::*,
    strategy::ValueTree,
    test_runner::{Config, RngAlgorithm, TestRng, TestRunner},
};
use record_filter::{CmpOp, FieldPath, Filter, Literal, Ordered, Pattern, Test};
use serde_json::{Map, Value};
use testcontainers_modules::{mongo::Mongo, testcontainers::runners::AsyncRunner};
use winston_mongodb::MongoBackend;

const DOCUMENTS: usize = 600;
const FILTERS: usize = 4000;

fn key() -> impl Strategy<Value = String> {
    prop_oneof![5 => Just("a"), 5 => Just("b"), 1 => Just("0")].prop_map(str::to_owned)
}

fn text() -> impl Strategy<Value = String> {
    prop::sample::select(vec![
        "",
        "x",
        "xy",
        "x\n",
        "a.c",
        "abc",
        "$x",
        "é",
        "2026-01-01T00:00:00Z",
    ])
    .prop_map(str::to_owned)
}

fn scalar() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        (-2i64..3).prop_map(Value::from),
        prop::sample::select(vec![1.0, 1.5, -0.0, 9_007_199_254_740_992.0]).prop_map(Value::from),
        prop::sample::select(vec![9_007_199_254_740_993_i64, i64::MAX]).prop_map(Value::from),
        text().prop_map(Value::from),
    ]
}

fn object(
    value: impl Strategy<Value = Value> + 'static,
) -> impl Strategy<Value = Map<String, Value>> {
    prop::collection::vec((key(), value), 0..3).prop_map(|entries| entries.into_iter().collect())
}

fn record() -> impl Strategy<Value = Map<String, Value>> {
    object(scalar().prop_recursive(3, 24, 3, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..3).prop_map(Value::Array),
            object(inner).prop_map(Value::Object),
        ]
    }))
}

fn path() -> impl Strategy<Value = FieldPath> {
    let keys = prop_oneof![
        8 => prop::collection::vec(key(), 1..4),
        1 => Just(vec!["timestamp".to_owned()]),
        1 => Just(vec!["_id".to_owned()]),
    ];
    keys.prop_map(|keys| FieldPath::from_segments(keys).unwrap())
}

fn ordered() -> impl Strategy<Value = Ordered> {
    prop_oneof![
        (-2i64..3).prop_map(Ordered::from),
        prop::sample::select(vec![1.5, 9_007_199_254_740_992.0, f64::NAN, f64::INFINITY])
            .prop_map(Ordered::from),
        prop::sample::select(vec![9_007_199_254_740_993_u64, u64::MAX]).prop_map(Ordered::from),
        text().prop_map(Ordered::from),
        (0i64..4, prop::sample::select(vec![0u32, 500_000_000, 1]))
            .prop_map(|(s, n)| Ordered::from(Utc.timestamp_opt(1_767_225_600 + s, n).unwrap())),
    ]
}

fn literal() -> impl Strategy<Value = Literal> {
    prop_oneof![
        Just(Literal::Null),
        any::<bool>().prop_map(Literal::from),
        ordered().prop_map(Literal::from),
    ]
}

fn test() -> impl Strategy<Value = Test> {
    let op = prop::sample::select(vec![CmpOp::Gt, CmpOp::Gte, CmpOp::Lt, CmpOp::Lte]);
    prop_oneof![
        Just(Test::Exists),
        literal().prop_map(Test::Eq),
        prop::collection::vec(literal(), 0..3).prop_map(Test::In),
        (op, ordered()).prop_map(|(op, bound)| Test::Cmp(op, bound)),
        (ordered(), ordered()).prop_map(|(low, high)| Test::Between(low, high)),
        text().prop_map(Test::StartsWith),
        text().prop_map(Test::EndsWith),
        text().prop_map(Test::Contains),
        prop::sample::select(vec!["^x$", "x", "abc|é", "x|", "", "a.c"])
            .prop_map(|source| Test::Regex(Pattern::new(source).unwrap())),
    ]
}

fn filter() -> impl Strategy<Value = Filter> {
    let leaf = (path(), test()).prop_map(|(path, test)| Filter::Field(path, test));
    leaf.prop_recursive(3, 16, 3, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..3).prop_map(Filter::And),
            prop::collection::vec(inner.clone(), 0..3).prop_map(Filter::Or),
            inner.prop_map(|f| !f),
        ]
    })
}

fn sample<T>(runner: &mut TestRunner, strategy: &impl Strategy<Value = T>) -> T {
    strategy.new_tree(runner).unwrap().current()
}

async fn ids(collection: &Collection<Document>, filter: Document) -> HashSet<i32> {
    collection
        .find(filter.clone())
        .await
        .unwrap_or_else(|e| panic!("{filter}: {e}"))
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .iter()
        .map(|d| d.get_i32("_id").unwrap())
        .collect()
}

#[tokio::test]
async fn a_pushed_query_and_its_residual_select_what_the_filter_matches() {
    let container;
    let uri = match env::var("WINSTON_MONGODB_TEST_URI") {
        Ok(uri) => uri,
        Err(_) => {
            container = Mongo::default().start().await.expect("start MongoDB");
            let port = container.get_host_port_ipv4(27017).await.unwrap();
            format!("mongodb://127.0.0.1:{port}/?directConnection=true")
        }
    };
    let collection: Collection<Document> = Client::with_uri_str(&uri)
        .await
        .unwrap()
        .database("winston_mongodb_test_db")
        .collection("agreement");
    collection.drop().await.unwrap();

    // Seeded, so a failure reproduces.
    let mut runner = TestRunner::new_with_rng(
        Config::default(),
        TestRng::deterministic_rng(RngAlgorithm::ChaCha),
    );
    let (record, filter) = (record(), filter());

    let mut records = Vec::new();
    let mut documents = Vec::new();
    for id in 0..DOCUMENTS as i32 {
        let mut fields = sample(&mut runner, &record);
        let mut document = bson::to_document(&fields).unwrap();
        let millis = 1_767_225_600_000 + i64::from(id % 4) * 1000;
        document.insert("_id", id);
        document.insert(
            "timestamp",
            Bson::DateTime(bson::DateTime::from_millis(millis)),
        );
        // The entry read back carries the date as an RFC 3339 string.
        let time = Utc.timestamp_millis_opt(millis).unwrap().to_rfc3339();
        fields.insert("timestamp".to_owned(), Value::String(time));
        records.push(Value::Object(fields));
        documents.push(document);
    }
    collection.insert_many(documents).await.unwrap();

    let (mut exact, mut partial, mut client_only) = (0, 0, 0);
    for _ in 0..FILTERS {
        let filter = sample(&mut runner, &filter);
        let plan = filter.plan(&MongoBackend);
        match (&plan.pushed, &plan.residual) {
            (_, None) => exact += 1,
            (Some(_), Some(_)) => partial += 1,
            (None, Some(_)) => client_only += 1,
        }
        let selected = ids(&collection, plan.pushed.clone().unwrap_or_else(|| doc! {})).await;
        for (id, record) in records.iter().enumerate() {
            let pushed = selected.contains(&(id as i32));
            let kept = pushed && plan.residual.as_ref().is_none_or(|r| r.matches(record));
            assert_eq!(
                kept,
                filter.matches(record),
                "{filter:?}\npushed {:?}\nrecord {record}",
                plan.pushed
            );
        }
    }
    println!("{exact} exact, {partial} partly pushed, {client_only} client only");
    assert!(exact > FILTERS / 5 && partial > 0);
}
