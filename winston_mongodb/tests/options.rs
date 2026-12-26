use std::time::Duration;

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
        "mongodb://user:31337?appName=x@host",
        "mongodb+srv://user:31337?appName=x@host",
    ] {
        let mut transport = MongoDBTransport::builder(uri, "db", "logs")
            .build()
            .unwrap();
        let entry = FormattedEntry::new(LogInfo::new("info", "a"), None);

        let err = transport.log(entry).await.unwrap_err();

        let printed = format!("{err} {err:?}");
        for password in ["hunter2", "31337"] {
            assert!(!printed.contains(password), "{printed}");
        }
        assert!(err.is_permanent(), "{err}");
        assert!(err.to_string().contains("connection string"), "{err}");
    }
}

#[test]
fn an_expiry_the_server_cannot_apply_is_refused() {
    let build = |age| {
        MongoDBTransport::builder("mongodb://localhost", "db", "logs")
            .expire_after(age)
            .build()
    };
    let longest = Duration::from_secs(2_147_483_647);
    for age in [Duration::from_secs(1), longest] {
        assert!(build(age).is_ok(), "{age:?}");
    }
    for age in [
        Duration::ZERO,
        Duration::from_millis(999),
        longest + Duration::from_nanos(1),
        Duration::MAX,
    ] {
        let err = build(age)
            .err()
            .unwrap_or_else(|| panic!("{age:?} accepted"));
        assert!(err.is_permanent() && err.to_string().contains("expire_after"));
    }
}
