use winston_mongodb::{MongoDBOptions, MongoDBTransport};
use winston_transport::{FormattedEntry, LogInfo, Transport};

#[test]
fn debug_output_leaves_the_connection_string_out() {
    let options = MongoDBOptions {
        connection_string: "mongodb://app:hunter2@db.example/".into(),
        database: "ops".into(),
        collection: "logs".into(),
    };
    let printed = format!("{options:?}");
    assert!(!printed.contains("hunter2"), "{printed}");
    assert!(printed.contains("ops"), "{printed}");
}

#[tokio::test]
async fn an_unreadable_connection_string_is_not_quoted_in_the_error() {
    for uri in [
        "mongodb://user:hunter2?x@host/",
        "mongodb://user:hunter2/x@host/",
        "mongodb+srv://user:hunter2?x@host/",
        "mongodb://user@host/?hunter2",
        "hunter2",
    ] {
        let mut transport = MongoDBTransport::builder(uri, "db", "logs").build();
        let entry = FormattedEntry::new(LogInfo::new("info", "a"), None);

        let err = transport.log(entry).await.unwrap_err();

        assert!(err.is_permanent(), "{err}");
        assert!(!format!("{err} {err:?}").contains("hunter2"), "{err:?}");
        assert!(err.to_string().contains("connection string"), "{err}");
    }
}
