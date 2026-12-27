# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Releases before this file are recorded in the git tags and history.

## [Unreleased]

## [0.4.0] - 2026-12-27

### Added

- `FileTransportBuilder::try_build`, which returns open errors instead of panicking.
- `rotate_handle`, to rename the log and drain its entries, and `FileSource` to read a JSON-lines log file.

### Changed

- Licensed under `MIT OR Apache-2.0` instead of `MIT` alone. Either license can be chosen.
- **Breaking:** The transport implements the `winston_transport` 0.8 traits. To query it, register it with `LoggerTransport::queryable`.
- **Breaking:** `level` and `format` are removed from the builder and options. Set them with `LoggerTransport::with_level` and `with_format`.
- **Breaking:** `FileTransport::new` returns an `io::Result`, and `FileTransportOptions::filename` is required.
- **Breaking:** Query results follow the order of the file and are no longer sorted by `timestamp`.
- Each write goes to the operating system before `log` returns, and `flush` and `close` wait for the disk.
- An ingest handle waits for the disk before it returns `Ok`.
- The minimum supported Rust version is 1.88.

### Removed

- **Breaking:** The `Proxy` implementation. Use `ingest_handle` and `rotate_handle` with `winston_transport::proxy`.

### Fixed

- A descending query with a limit returns the newest matches instead of the oldest.
- `start` skips that many matching entries instead of that many lines of the file.
- A line that is not UTF-8 is skipped instead of failing the query.
- An entry written after a line cut short by a crash is no longer joined to it.
- Entries are no longer written to a file that has been deleted or renamed by something else; the path is opened again (Unix).
- Buffered entries are no longer lost when the process is killed.

[Unreleased]: https://github.com/ifeanyi-ugwu/winston_logger_rs/compare/winston_file-v0.4.0...HEAD
[0.4.0]: https://github.com/ifeanyi-ugwu/winston_logger_rs/compare/winston_file-v0.3.1...winston_file-v0.4.0
