# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Releases before this file are recorded in the git tags and history.

## [Unreleased]

## [0.6.0] - 2026-12-27

### Added

- Builder settings `write_timeout`, `retry_window`, `expire_after`, `text_index` and `create_indexes`, and `builder_with_client` for an existing client.
- `ensure_indexes`, `ingest_handle`, `idempotent_ingest_handle`, and `consume_handle` to move entries out.
- `RejectedEntries`, which names the entries of a batch that could not be stored.
- `tokio_spawner`, and the `mongodb` driver re-exported.

### Changed

- Licensed under `MIT OR Apache-2.0` instead of `MIT` alone. Either license can be chosen.
- **Breaking:** The transport implements the `winston_transport` 0.8 traits. Build it inside a tokio runtime. To query it, register it with `LoggerTransport::queryable`.
- **Breaking:** `builder(..).build()` returns a `TransportResult<MongoDBTransport>` with no background task to spawn, and `new` returns the transport without a `Result`.
- **Breaking:** `MongoDBTransportBuilder::new` is removed. Use `MongoDBTransport::builder`.
- **Breaking:** The `text` index on `message` is no longer created by default. Call `text_index(true)` if your own `$text` searches need it. An existing index stays.
- **Breaking:** Metadata named `level`, `message` or `_id` is stored with a `meta_` prefix, and a `timestamp` that is not RFC 3339 as `original_timestamp`. The prefix is repeated if the metadata already has that name.
- **Breaking:** A query returns `_id` only when `fields` names it.
- A document's `timestamp` is taken from the entry's RFC 3339 `timestamp`, if it has one, instead of the time of the write.
- **Breaking:** When the queue is full, the newest entry is dropped. Set `LoggerTransport::with_overflow_policy` to block.
- The minimum supported Rust version is 1.88.

### Removed

- **Breaking:** `spawn`, `spawn_with_tokio_thread`, `MongoDBTask` and `shutdown`. Close the logger instead.

### Fixed

- An entry with a `timestamp` in its metadata no longer produces a document with two, which made queries that reached it fail.
- An unreachable server, a bad connection string or a refused index no longer panics the background task and stops all later writes.
- A write to a server that stops answering times out instead of waiting indefinitely.
- One entry that cannot be stored no longer fails the rest of its batch.
- Integers above `i64` range can be stored.
- With serde_json's `arbitrary_precision`, an integer beyond `u64` or below `i64::MIN` of up to 34 digits is no longer rounded to a double.
- `flush` and `close` wait for writes to finish.
- A `limit` of 0 returns nothing instead of everything.
- A `limit` above `i64::MAX` no longer cuts the results short or panics, and a `start` above it returns nothing instead of an error.

[Unreleased]: https://github.com/ifeanyi-ugwu/winston_logger_rs/compare/winston_mongodb-v0.6.0...HEAD
[0.6.0]: https://github.com/ifeanyi-ugwu/winston_logger_rs/compare/winston_mongodb-v0.5.1...winston_mongodb-v0.6.0
