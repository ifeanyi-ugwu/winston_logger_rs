# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Releases before this file are recorded in the git tags and history.

## [Unreleased]

## [0.2.0] - 2026-12-27

### Added

- `DirectLayer`, which sends events to formats and transports without a `Logger`.
- `WinstonLayer::with_span_events`, for entries when spans open and close.
- `module_path` on entries, when it differs from `target`.

### Changed

- Licensed under `MIT OR Apache-2.0` instead of `MIT` alone. Either license can be chosen.
- **Breaking:** Requires `winston` 0.9.
- **Breaking:** An event field named `level` is stored as `meta_level`, and a span field named `message` as `meta_message`.
- An error field is one string that includes its sources.
- The layer's level limits only this layer, so other layers in the registry see every event. Add a `LevelFilter` to the registry to disable verbose events everywhere.
- The minimum supported Rust version is 1.88.

### Fixed

- Events emitted by a transport while it writes are no longer logged again, which could loop or deadlock.
- Two of these layers in one registry no longer panic when a span is created.
- An event field named `file`, `line` or `target` is no longer overwritten by the source location.
- A span field named `target`, `module_path`, `file` or `line` is no longer reported as the source location of events and spans inside that span.
- A span field named `message` no longer becomes the message of an event that has none, and one named `level` no longer replaces the level in flat output.
- NaN and infinite values are stored as text instead of 0.
- Events bridged from the `log` crate keep their own target and location.
- Raising the logger's level at runtime now takes effect for call sites already seen.

[Unreleased]: https://github.com/ifeanyi-ugwu/winston_logger_rs/compare/winston_tracing-v0.2.0...HEAD
[0.2.0]: https://github.com/ifeanyi-ugwu/winston_logger_rs/compare/winston_tracing-v0.1.1...winston_tracing-v0.2.0
