# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Releases before this file are recorded in the git tags and history.

## [Unreleased]

## [0.5.0] - 2026-12-27

### Added

- `archive::ship_rotated_files`, which sends rotated files to another transport and deletes them.
- `rotation_handle`, to list rotated files, and `ingest_handle`, to accept batches.
- `DailyRotateFileBuilder` is exported, so it can be named.

### Changed

- Licensed under `MIT OR Apache-2.0` instead of `MIT` alone. Either license can be chosen.
- **Breaking:** The transport implements the `winston_transport` 0.8 `Transport` trait.
- **Breaking:** `level` and `format` are removed from the builder. Set them with `LoggerTransport::with_level` and `with_format`.
- **Breaking:** `build` returns `std::io::Result` instead of `Result<_, String>`, so a caller can tell the causes apart by `ErrorKind`.
- **Breaking:** A date pattern must include the year, have no path separator and render a date that can be read back from the file name; `build` returns an error otherwise.
- `max_files` does not count empty files, and empty files of past dates are deleted.
- Old files are also pruned at startup, not only on rotation.
- Each write goes to the operating system before `log` returns, and `flush` and `close` wait for the disk.
- An ingest handle waits for the disk before it returns `Ok`.
- The minimum supported Rust version is 1.88.

### Fixed

- The first file of each date is created in `dirname`, not the working directory.
- `max_files` works when `filename` has no directory part.
- `max_files` no longer deletes unrelated files whose names start with the log's name, and orders files by the date in their names instead of modification time.
- A failed rotation no longer panics; entries keep going to the current file and rotation is retried.
- `build` returns an error for a file that cannot be created or an invalid date pattern instead of panicking.
- Entries are no longer written to a file that has been deleted or renamed by something else (Unix).
- Cleanup no longer prints `Detected log file:` lines to standard output.
- With local dates, files started while clocks repeat a time sort after older ones: they keep the last date before the change and are numbered on. `max_files` deleted them before older files, and they were listed and shipped out of order.

### Security

- A compressed file no longer gets default permissions, which could expose a log that others were not allowed to read.

[Unreleased]: https://github.com/ifeanyi-ugwu/winston_logger_rs/compare/winston_daily_rotate_file-v0.5.0...HEAD
[0.5.0]: https://github.com/ifeanyi-ugwu/winston_logger_rs/compare/winston_daily_rotate_file-v0.4.2...winston_daily_rotate_file-v0.5.0
