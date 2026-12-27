# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Releases before this file are recorded in the git tags and history.

## [Unreleased]

## [0.8.0] - 2026-12-27

### Added

- `Queryable` and `Ingestible` traits for reading entries back and accepting batches.
- `Retry`, a wrapper that retries failed writes for a bounded time, and waits as long as a transient error asks.
- `TransportError`, which separates permanent errors from ones worth retrying and can carry a delay with `with_retry_after`.
- `proxy` module to copy entries between transports (`pipe_to_ingest`, `fan_out_to_ingests`, `DrainReceipt`, `content_id`). It replaces the `winston_proxy_transport` crate.
- `LogQuery::all`, which reads every entry, oldest first.
- `LogQuery::project`, which trims an entry to the query's `fields`, for a transport that answers queries.

### Changed

- Licensed under `MIT OR Apache-2.0` instead of `MIT` alone. Either license can be chosen.
- **Breaking:** `Transport<L>` is redesigned. `log` is `async`, takes `&mut self` and returns a `TransportResult`; a `MEDIUM` constant is required; the entry type defaults to `FormattedEntry`. `query` moves to `Queryable`. `log_batch` is called only when `BATCHED` is `true`.
- **Breaking:** `LogQuery` is `#[non_exhaustive]`. Build it with `LogQuery::new` or `LogQuery::all` instead of a struct literal.
- **Breaking:** `LogQuery::filter` takes a `record_filter::Filter`.
- **Breaking:** `LogQuery::from`, `until` and `search_term` return a `Result`.
- **Breaking:** `LogQuery::order` takes an `Order`, which no longer converts from text or integers. Parse text with `str::parse`.
- **Breaking:** `LogQuery::search_term` holds a `Pattern` instead of a `Regex`.
- **Breaking:** A `limit` of 0 selects nothing. Leave the limit unset, or use `LogQuery::all`, for no limit.
- **Breaking:** A time given alone with an offset (`12:30+02:00`), an offset alone (`UTC+07:00`, `Z+07`) and a compact time ending in `UTC+0200` or `Z+0200` are no longer accepted as query times. Give a full date and offset.
- **Breaking:** `now`, `today`, `yesterday` and `tomorrow` no longer combine with other terms in a query time. Write `now -1 hour` as `-1 hour`, and `yesterday 2 hours` as `-1 day 2 hours`.
- **Breaking:** In a query time, the count follows `last` and `next`: `last 2 weeks`, not `2 last weeks`.
- Words in query times are accepted in any case.
- **Breaking:** In query times, `today`, `yesterday` and `tomorrow` are the local midnight that starts that day, and a weekday name is the most recent such day. Use `now` or `1 day ago` for the old meaning of `today` and `yesterday`. `until("today")` leaves today out; use `until("now")` to include it.
- The minimum supported Rust version is 1.88.

### Fixed

- A query time without an offset uses the local offset of the date it names, not the one in force now.
- Relative query times are no longer a day off when the local and UTC dates differ.
- A count too large for a query time is an error instead of a panic.
- A time that does not parse is an error instead of removing that end of the time window.
- An invalid search term is an error instead of a panic.
- An unrecognised order is an error instead of selecting descending.

### Removed

- **Breaking:** `ThreadedTransport` and `BatchedTransport`. The logger runs each transport on its own worker; for bulk writes, set `BATCHED` and override `log_batch`.
- **Breaking:** The `transport_adapters` module. `WriterTransport` is now `winston::transports::WriterTransport`. `TransportWriter`, `TransportWriterRef` and `WriterTransportRef` have no replacement.
- **Breaking:** The `query_dsl` module and its macros. Build filters with `record_filter`.

[Unreleased]: https://github.com/ifeanyi-ugwu/winston_logger_rs/compare/winston_transport-v0.8.0...HEAD
[0.8.0]: https://github.com/ifeanyi-ugwu/winston_logger_rs/compare/winston_transport-v0.7.1...winston_transport-v0.8.0
