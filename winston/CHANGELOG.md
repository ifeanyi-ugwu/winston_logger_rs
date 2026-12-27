# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Releases before this file are recorded in the git tags and history.

## [Unreleased]

## [0.9.0] - 2026-12-27

### Added

- `Logger::clear_transports` and `winston::clear_transports`, which remove every transport.
- `LoggerBuilder` and `TransportBuilder` are exported, so callers can name them.
- A `TransportBuilder` chain without `add`, or a `LoggerBuilder` chain without `build`, is an `unused_must_use` warning.
- Per-transport `with_overflow_policy`, `with_queue_capacity` and `on_error`, and `LoggerTransport::structured` for transports that take the entry unrendered.
- `Logger::transport_stats` and `Logger::subscribe_backpressure`.
- `Logger::child`, which adds fixed metadata to every entry logged through it.
- `Logger` is `Clone`. Its handles share the transports, which close when the last handle drops.
- `flush_async`, `close_async` and `init_guarded`.
- The `async-log` feature, with `log_async` and async logging macros.
- `LoggerBuilder::spawner` and `Logger::new_with_spawner` to choose where workers run, with `default_spawner`, `single_threaded_spawner` and `pooled_spawner`.
- `is_delivering`, the `Sink` trait with its `Offer`, `Pending` and `Settled` types, and the `Queued`, `Fanout`, `Formatted` and `WriteSink` sinks.
- `log!(@global, level, message, metadata)`, which logs to the global logger when the message is a variable.

### Changed

- Licensed under `MIT OR Apache-2.0` instead of `MIT` alone. Either license can be chosen.
- **Breaking:** `configure` takes `LoggerOptions` instead of `Option<LoggerOptions>`. Replace `configure(Some(options))` with `configure(options)` and `configure(None)` with `clear_transports()`.
- **Breaking:** `configure` changes only what the options set. A change of level, format or level table keeps the transports; to remove them, call `clear_transports`. An unset level, format or level table is no longer reset to its default, so set it explicitly if you relied on that. There is no longer a way to have no level filter: name the least severe level instead.
- **Breaking:** The fields of `LoggerOptions` are private and it is no longer `Clone`. Set them with its methods, and build a new value for each call.
- **Breaking:** Transports implement the new `Transport` trait; see the `winston_transport` changelog. Use it with the matching releases of the transport crates.
- **Breaking:** `LogQuery` changed: its setters return `Result` or take new types, it is `#[non_exhaustive]`, and named days in query times mean midnight. See the `winston_transport` changelog.
- **Breaking:** Only transports registered as queryable are queried. Wrap a file transport in `LoggerTransport::queryable`, or use `queryable_transport` on the builder; `.transport(..)` alone returns no query results.
- **Breaking:** `query` is async and returns one result per queryable transport instead of one combined `Result`. Use `query_blocking` from synchronous code.
- **Breaking:** `flush` returns `Result<(), FlushError>` instead of `Result<(), String>`.
- **Breaking:** `add_transport` and `TransportBuilder::add` return `Result<TransportHandle, AddTransportError>`, an error when the logger is closed or the transport is already attached.
- **Breaking:** `channel_capacity`, `backpressure_strategy` and `BackpressureStrategy` are removed. Set `with_queue_capacity` and `with_overflow_policy` on each transport.
- **Breaking:** `is_level_enabled_fast` is renamed to `is_level_enabled`.
- **Breaking:** `Logger::logi` is renamed to `log_prechecked`.
- **Breaking:** `LoggerTransport` is no longer generic over the entry type, and formats are `logform` 0.8 formats.
- **Breaking:** `stdout()` and `stderr()` return a `LoggerTransport` and write on the calling thread. Attach one with `add_transport(stdout().with_level("info"))`; `transport(stdout())` and `LoggerTransport::new(stdout())` do not compile. `WriterTransport` is still there for other writers.
- **Breaking:** When a transport has its own format, the logger format's transforms (such as `timestamp`) now run first instead of being skipped.
- **Breaking:** A format made only of transforms, such as `timestamp()` or `colorize()`, needs `.into_pipeline()` when passed to `format` or `with_format`. A chain ending in a renderer such as `json()` works as is.
- **Breaking:** A `LoggerTransport` can be attached once, its clones included; attaching it again adds nothing. `add_transport` returns an error; the builder and `configure` report it on stderr. Build one for each logger. A `configure` that lists a clone of a transport the logger is running keeps it running, under the clone's level and format, and one in which no transport can be attached keeps the current ones.
- **Breaking:** `LoggerTransport::get_transport` is removed.
- **Breaking:** Each transport has its own queue and worker, so a slow transport no longer delays the others until its queue fills. A full queue blocks the caller for local transports and drops the newest entry for remote ones. Set `with_overflow_policy` to block for a remote one.
- **Breaking:** `flush`, `close` and other blocking calls panic inside a `futures` executor. Use `flush_async` and `close_async` there.
- While there is no transport, only the first 1024 entries are held for the next one. Later ones are dropped, and the count is reported on stderr.
- **Breaking:** An entry with an empty message and no metadata is delivered instead of discarded.
- **Breaking:** `log!`, `log_async!`, `meta!` and the generated level macros and methods drop the `r#` of a raw identifier in the level and in keys: `r#type = 1` sets the key `type`, not `r#type`.
- The minimum supported Rust version is 1.88.

### Fixed

- `meta!` and `create_log_methods!` no longer require the caller to depend on `serde_json`.
- An entry at a level the level table lacks was dropped with no message. Each such name is now reported on stderr once, for up to 16 names per table. To silence one, add it to the table as less severe than the level in force.
- A level table without the level in force no longer discards every entry. A level name the table lacks, for the logger or a transport, is reported on stderr and counts as unset. The logger then uses `info` if the table has it, and its least severe level if not.
- Entries held while there is no transport are delivered when one is added, without waiting for another `log` or `flush` call.
- `configure` no longer loses entries held while there is no transport.
- Logging after `close` no longer blocks the caller for good once the queue fills.
- A direct sink that panics in `flush` or `close` no longer unwinds into the call, or keeps the other transports from being flushed or closed. The same holds for the children of a `Fanout`.
- `flush` called from several threads no longer returns before the caller's own entries are written.
- Macros from `create_level_macros!` called without metadata compile in expression position, such as a `match` arm.
- `create_log_methods!` and `create_level_macros!` accept a trailing comma after the last level.
- The macros generated by `create_level_macros!` and `create_async_level_macros!` accept a trailing comma in a call, such as `info!(logger, "ready",)`.
- `log!` and `log_async!` accept a trailing comma after a metadata expression, such as `log!(logger, info, "ready", meta!(id = 1),)`.

[Unreleased]: https://github.com/ifeanyi-ugwu/winston_logger_rs/compare/winston-v0.9.0...HEAD
[0.9.0]: https://github.com/ifeanyi-ugwu/winston_logger_rs/compare/winston-v0.8.2...winston-v0.9.0
