use winston_mongodb::MongoDBOptions;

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
