mod common;

use common::MockTransport;
use logform::{LogInfo, Meta};
use serde_json::json;
use winston::{LogQuery, Logger};

fn bindings(pairs: &[(&str, &str)]) -> Meta {
    let mut meta = Meta::new();
    for (k, v) in pairs {
        meta.insert(k.to_string(), json!(v));
    }
    meta
}

fn meta_of(entry: &LogInfo, key: &str) -> Option<serde_json::Value> {
    entry.meta.get(key).cloned()
}

#[test]
fn child_adds_bindings_and_shares_transports() {
    let transport = MockTransport::new();
    let root = Logger::builder().transport(transport.clone()).build();
    let child = root.child(bindings(&[("request", "r1")]));

    root.log(LogInfo::new("info", "from root"));
    child.log(LogInfo::new("info", "from child"));
    root.flush().unwrap();

    let logs = transport.get_logs();
    assert_eq!(logs.len(), 2);
    assert_eq!(meta_of(&logs[0], "request"), None);
    assert_eq!(meta_of(&logs[1], "request"), Some(json!("r1")));
}

#[test]
fn entry_key_wins_over_binding_and_child_wins_over_parent() {
    let transport = MockTransport::new();
    let root = Logger::builder().transport(transport.clone()).build();
    let parent = root.child(bindings(&[("a", "parent"), ("b", "parent")]));
    let child = parent.child(bindings(&[("b", "child")]));

    let mut entry = LogInfo::new("info", "x");
    entry.meta.insert("a".to_string(), json!("entry"));
    child.log(entry);
    root.flush().unwrap();

    let logs = transport.get_logs();
    assert_eq!(meta_of(&logs[0], "a"), Some(json!("entry")));
    assert_eq!(meta_of(&logs[0], "b"), Some(json!("child")));
}

#[test]
fn dropping_a_child_does_not_close_the_logger() {
    let transport = MockTransport::new();
    let root = Logger::builder().transport(transport.clone()).build();
    drop(root.child(bindings(&[("k", "v")])));

    root.log(LogInfo::new("info", "still open"));
    root.flush().unwrap();
    assert_eq!(transport.log_count(), 1);
}

#[test]
fn query_reports_each_transport_separately() {
    let a = MockTransport::new();
    let b = MockTransport::new();
    let logger = Logger::builder()
        .queryable_transport(a.clone())
        .queryable_transport(b.clone())
        .build();

    logger.log(LogInfo::new("info", "same"));
    logger.flush().unwrap();

    let results = logger.query_blocking(&LogQuery::new());
    assert_eq!(results.len(), 2);
    for r in &results {
        assert_eq!(r.result.as_ref().unwrap().len(), 1);
    }
    assert_ne!(results[0].handle, results[1].handle);
}

#[test]
fn query_skips_transports_that_cannot_be_queried() {
    struct Plain;
    impl winston_transport::Transport for Plain {
        const MEDIUM: winston_transport::Medium = winston_transport::Medium::Local;

        async fn log(
            &mut self,
            _: logform::FormattedEntry,
        ) -> winston_transport::TransportResult<()> {
            Ok(())
        }
    }
    let queryable = MockTransport::new();
    let logger = Logger::builder()
        .transport(Plain)
        .queryable_transport(queryable.clone())
        .build();
    logger.log(LogInfo::new("info", "x"));
    logger.flush().unwrap();

    assert_eq!(logger.query_blocking(&LogQuery::new()).len(), 1);
}

#[test]
fn flush_async_and_close_async_deliver_entries() {
    let transport = MockTransport::new();
    let logger = Logger::builder().transport(transport.clone()).build();

    futures::executor::block_on(async {
        logger.log(LogInfo::new("info", "a"));
        logger.flush_async().await;
        assert_eq!(transport.log_count(), 1);

        logger.log(LogInfo::new("info", "b"));
        logger.close_async().await;
    });
    assert_eq!(transport.log_count(), 2);

    logger.log(LogInfo::new("info", "after close"));
    assert_eq!(transport.log_count(), 2);
}
