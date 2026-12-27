# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Releases before this file are recorded in the git tags and history.

## [Unreleased]

## [0.5.0] - 2026-12-27

### Added

- `tokio_spawner`, for running the logger's workers on tokio.
- `configure_client`, to adjust the `reqwest` client, for example for a private CA or a proxy.
- `HttpError`, with the status code and `Retry-After` of a rejected request. `Retry` waits out a `Retry-After` given in seconds, up to one hour.
- `ingest_handle`, to accept batches from another transport.

### Changed

- Licensed under `MIT OR Apache-2.0` instead of `MIT` alone. Either license can be chosen.
- **Breaking:** The transport implements the `winston_transport` 0.8 `Transport` trait and needs a tokio runtime with time and IO enabled. Build it inside one, or use `tokio_spawner`. On a current-thread runtime, use `close_async` and `flush_async`.
- **Breaking:** `build` returns `Result<_, BuildError>` instead of panicking. A URL whose scheme is not `http` or `https` is refused.
- **Breaking:** `level` and `format` are removed from the builder. Set them with `LoggerTransport::with_level` and `with_format`.
- **Breaking:** `HttpTransportOptions` and `HttpTransport::new` are removed. Build the transport with `HttpTransport::builder`.
- **Breaking:** Each entry carries an `_id` derived from its content, so a receiver can drop repeats. A receiver that refuses unknown fields has to allow it.
- **Breaking:** When the queue is full, the newest entry is dropped instead of stalling the caller. Set `LoggerTransport::with_overflow_policy` to block.
- The minimum supported Rust version is 1.88.

### Removed

- **Breaking:** `batch_size`. Entries waiting in the queue are sent together, up to 64 in one JSON array; a single entry is sent as an object.
- **Breaking:** The `Proxy` implementation. Use `ingest_handle` with `winston_transport::proxy`.

### Fixed

- An `Authorization` entry in `headers` replaces the credentials in the URL. Before, both were sent.
- A redirect is an error. Before, a redirected POST could be repeated as a GET without its body and count as delivered.
- A batch that fails to send is no longer discarded with only a line on standard error; the error reaches the logger and can be retried with `Retry`.

### Security

- Error messages no longer include the URL, which can carry a token.

[Unreleased]: https://github.com/ifeanyi-ugwu/winston_logger_rs/compare/winston_http-v0.5.0...HEAD
[0.5.0]: https://github.com/ifeanyi-ugwu/winston_logger_rs/compare/winston_http-v0.4.0...winston_http-v0.5.0
