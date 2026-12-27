# winston_mongodb

![Crates.io](https://img.shields.io/crates/v/winston_mongodb)
![docs.rs](https://img.shields.io/docsrs/winston_mongodb)

A [winston](https://docs.rs/winston) transport that stores log entries in MongoDB, one document
each, and queries them back.

## Install

```toml
[dependencies]
winston = "0.9"
winston_mongodb = "0.6"
winston_transport = "0.8"
tokio = { version = "1", features = ["full"] }
```

Requires Rust 1.88.

## Quick start

Start a server with `docker run --rm -p 27017:27017 mongo`. This is
[`examples/quickstart.rs`](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/winston_mongodb/examples/quickstart.rs);
run it with `cargo run -p winston_mongodb --example quickstart`.

```rust,no_run
use std::time::Duration;

use winston::{log, LogQuery, Logger, LoggerTransport};
use winston_mongodb::MongoDBTransport;
use winston_transport::Retry;

#[tokio::main]
async fn main() {
    let mongodb = MongoDBTransport::builder("mongodb://localhost:27017", "app", "logs")
        .build()
        .expect("valid options");
    let retrying = Retry::new(mongodb, Duration::from_secs(30));
    let logger = Logger::builder()
        .transport(
            LoggerTransport::queryable(retrying)
                .on_error(|op, error| eprintln!("mongodb {op:?}: {error}")),
        )
        .build();

    log!(logger, info, "application started", port = 8080);
    log!(logger, warn, "disk space low", used_percent = 92);
    logger.flush_async().await;

    let warnings = LogQuery::new().levels(vec!["warn"]);
    for result in logger.query(&warnings).await {
        for entry in result.result.expect("query") {
            println!("[{}] {}", entry.level, entry.message);
        }
    }

    logger.close_async().await;
}
```

The first entry is stored as:

```text
{ _id: ObjectId(…), timestamp: ISODate(…), level: "info", message: "application started", port: 8080 }
```

## What to know before you adopt it

**A tokio runtime is required.** Build the transport inside one. It remembers that
runtime, so the logger can use any spawner. On a current-thread runtime, call
`flush_async` and `close_async`: the blocking versions hold the thread the driver
needs.

**It connects on the first write.** Building the transport does not touch the network.
A wrong address or password therefore shows up in the `on_error` hook, not at startup.
Call `ensure_indexes().await` before handing the transport to the logger to fail early.

**Writes are batched.** Entries that queue up while a write is in progress go out
together in the next one, up to 64 at a time. There is no delay and no setting for it.

**Failures.** A write fails after 10 s without an answer (`write_timeout`). With a
connection string, finding no server fails after 5 s unless the string sets
`serverSelectionTimeoutMS`. A batch that always takes longer than `write_timeout`, over a
slow link for example, never completes: each retry starts it again. The transport itself does not retry. Wrap it in `Retry` to
ride out an outage. A retried batch is stored once, even if the first attempt stored
part of it, as long as the retry comes within the `retry_window` of 60 s. Keep that
above the `Retry` limit plus the write timeout. If `Retry` gives up on a batch and an
equal one is logged next, within the window, it counts as a retry and the two are stored
once; a `timestamp` in the metadata keeps them apart. While MongoDB is down the queue fills, and
then the newest entries are dropped.

**An entry MongoDB cannot store** (a document over 16 MiB, a failed schema validation) is
reported and not retried. The rest of its batch is stored. The error hook can list the
rejected ones:

```rust
use winston_mongodb::RejectedEntries;
use winston_transport::TransportError;

fn report(error: &TransportError) {
    if let Some(batch) = error.downcast_ref::<RejectedEntries>() {
        for entry in &batch.rejected {
            eprintln!("entry {} of {}: {}", entry.index, batch.total, entry.reason);
        }
    }
}
```

**Indexes.** After its first successful write the transport asks for two, in the
background: `timestamp`, and `level` with `timestamp`. It asks once and reports nothing,
so a user that may only insert can still log. A short-lived process can exit before the
request is made. `ensure_indexes().await` waits for the indexes and returns an error.
Turn the automatic request off with `create_indexes(false)`.

**Text index.** `text_index(true)` adds one on `message` for `$text` searches of your
own. No query here uses it. It reads a document's language from `winston_text_language`.
A collection that already has a text index keeps it. If that index reads MongoDB's
default key, `language`, the server rejects entries whose `language` metadata is not a
language it knows. Drop such an index if you do not use it, for example with
`db.logs.dropIndex("message_text")`.

**Entries are kept forever** unless you set `expire_after`. MongoDB then deletes each
document that long after its `timestamp`. The expiry is part of the `timestamp` index:
with `create_indexes(false)`, or when only an ingest handle writes, call
`ensure_indexes()`. The setting has no effect on a collection that
already has a `timestamp_1` index without it, such as one made by an earlier run: the
server refuses the change (code 85), and only `ensure_indexes()` reports that. Drop the
index first with `db.logs.dropIndex("timestamp_1")`.

**How an entry is stored.** Its metadata sits beside `timestamp`, `level` and
`message`. Metadata named `level`, `message` or `_id` gets a prefix: `meta_level`,
`meta_message`, `meta__id`. An RFC 3339 `timestamp` in the metadata dates the entry, to
the millisecond, and reads back in UTC. Any other `timestamp` is kept as
`original_timestamp`, and the entry is dated by the write. If the metadata already has
the new name, the prefix is repeated, as in `meta_meta_level` or
`original_original_timestamp`. An integer beyond `i64` of up to 34 digits is stored as
a `Decimal128` and read back as an integer. A longer one, possible only with
serde_json's `arbitrary_precision`, is stored as the nearest double. A program built
without that feature reads a stored integer that fits neither `i64` nor `u64` as
`{"$numberDecimal": "18446744073709551616"}`.

**Metadata keys are sent unchanged.** Servers before 5.0 reject an entry with a
top-level key that starts with `$`, and it is reported as above. The names `$ref` and
`$id` make a nested object a DBRef to MongoDB. A key with a dot is stored, but queries
from other tools read `a.b` as `b` inside `a`.

## Options

```rust
use std::time::Duration;
use winston_mongodb::MongoDBTransport;

fn transport() -> MongoDBTransport {
    MongoDBTransport::builder("mongodb://localhost:27017", "app", "logs")
        .write_timeout(Duration::from_secs(3))
        .expire_after(Duration::from_secs(30 * 24 * 60 * 60))
        .build()
        .expect("an expiry MongoDB accepts")
}
```

`MongoDBTransport::builder_with_client` takes a client you already have, for custom TLS,
pool or credential settings. The driver is re-exported as `winston_mongodb::mongodb`.

## Moving entries in and out

| Handle | Use |
|---|---|
| `query_handle()` | read entries |
| `ingest_handle()` | store a batch from another transport |
| `idempotent_ingest_handle()` | the same, keyed on content: storing an entry twice keeps one |
| `consume_handle()` | `query_consuming` reads entries and `delete_consumed` deletes the ones read, once they are shipped |

The helpers that connect two transports are in
[`winston_transport::proxy`](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/winston_transport/src/proxy.rs).

## Development

`cargo test -p winston_mongodb` needs no server. `--features container-tests` also runs
the tests against a real MongoDB, in Docker or at `WINSTON_MONGODB_TEST_URI`.

API docs: `cargo doc -p winston_mongodb --open`. See
[CONTRIBUTING.md](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/CONTRIBUTING.md).

## License

Licensed under either the [Apache License, Version 2.0](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/LICENSE-APACHE) or the
[MIT license](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/LICENSE-MIT), at your option.
