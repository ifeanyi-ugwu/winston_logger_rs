# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Releases before this file are recorded in the git tags and history.

## [Unreleased]

## [0.8.0] - 2026-12-27

### Added

- `Finalizer` trait, `FormattedEntry`, `FormatPipeline`, `IntoFormatPipeline` and `FinalizeExt`, for running transforms once and rendering separately.
- `Option<F>` and `Arc<F>` can be used as formats.
- `TimeZone` and `Timestamp::with_timezone`, for timestamps in local time.
- `LogInfo::from_parts` and `LogInfo::extra_meta`.
- The types behind the format functions, such as `Colorizer`, `Padder` and `CliFormat`, and `ChainedFormat` are exported, so they can be named and their methods are documented.

### Changed

- Licensed under `MIT OR Apache-2.0` instead of `MIT` alone. Either license can be chosen.
- **Breaking:** `Format` is now `Format<In>` with an associated `Out`; `type Input` is gone. Write `impl Format<LogInfo> for T { type Out = LogInfo; .. }`. A format that renders text implements `Finalizer`.
- **Breaking:** `json`, `simple`, `printf`, `logstash`, `pretty_print` and `cli` no longer write their output into `LogInfo::message`. Applied as a format they return a `FormattedEntry`, with the text in `rendered` and the entry unchanged in `info`. Such a format comes last in a chain.
- **Breaking:** `LogInfo::meta` is a `Meta` instead of a `HashMap<String, Value>`. `Meta` converts from a `HashMap`.
- **Breaking:** `LogInfo` is `#[non_exhaustive]`. Build it with `LogInfo::new` or `LogInfo::from_parts` instead of a struct literal.
- **Breaking:** `Display` for `LogInfo` writes the level, message and metadata, not only the message. Read `info.message` for the message alone.
- **Breaking:** `Timestamp::with_format` returns a `Result`; an invalid pattern is an error here instead of a panic on each log call.
- **Breaking:** `colorize` no longer turns on colour output for the `colored` crate across the whole process. Call `colored::control::set_override(true)` if other output relied on it.
- The default timestamp has millisecond precision and a `Z` suffix, for example `2024-05-01T12:00:00.123Z`.
- `timestamp()` without a format keeps a `timestamp` the entry already has.
- A timestamp format is parsed once, by `with_format`, and no longer on every entry.
- chrono 0.4.40 or later is required.
- `simple` prints `padding` and `splat` metadata like any other key.
- `colorize`, `pad_levels` and `cli` cover the levels of both the `cli` and `rust` sets by default, which can change padding widths.
- The `hidden` colour name is no longer accepted. `grey`, `gray`, `inverse` and space-separated lists are.
- `logstash` writes `@timestamp` with millisecond precision and a `Z` suffix when it generates or converts one.
- The minimum supported Rust version is 1.88.
- **Breaking:** `config::*::levels` returns `u8` ranks, the type the level options of `winston` take.
- **Breaking:** `with_color` and `with_colors` of `colorize` and `cli` accept anything that converts into a `serde_json::Value`, such as a plain string or a `config::*::colors` table. A colour converted with `.into()` in the call no longer compiles, since its target type is ambiguous; pass the value itself. Neither does a call that names the type parameter of `with_colors`.
- **Breaking:** `log_info!` drops the `r#` of a raw identifier in the level and in keys: `r#type = 1` sets the key `type`, not `r#type`.

### Fixed

- `log_info!` accepts a trailing comma after the last `key = value` pair.
- Metadata named `level` or `message` no longer replaces the entry's own level or message in output.
- `LogInfo::from_value` and parsing from a string keep the custom fields of `json` output.
- Parsing the `[level] message {..}` form no longer cuts the message at the first brace or splits values on commas inside quotes.
- Parsing the `[level] message {..}` form keeps brackets inside an array item (`[a[1], 2]`) and the items after an array nested past 16 levels, instead of losing items or the whole metadata block.
- `logstash` reads a numeric timestamp in milliseconds as milliseconds.
- `simple` writes metadata in a fixed order.
- `pad_levels` pads a level that `colorize` has already coloured.
- `pad_levels` and `cli` pad a level outside their set, such as `notice` or `critical`, to the same column with at least one filler character. `cli` no longer writes `notice:message` without a space, and `pad_levels` no longer leaves the message of such a level untouched.
- `metadata` no longer loses an entry already under its target key when that entry is excluded or not listed; it moves into the new object.
- A `colorize` colour made only of unknown names no longer strips the colour from the level.
- `colorize` reports non-string items in a colour array on stderr, and an array with nothing but such items no longer strips the colour from the level.
- `pad_levels` and `cli` align level names with non-ASCII characters; the width was measured in bytes.
- `logstash` keeps the fraction of a fractional epoch `timestamp`, to the nearest millisecond.

### Security

- `pretty_print` escapes control characters, terminal escape sequences, bidirectional controls and invisible characters in keys and values, so a logged value cannot forge lines or hide text. The colours written by `colorize` still pass through in the level and message.

[Unreleased]: https://github.com/ifeanyi-ugwu/winston_logger_rs/compare/logform-v0.8.0...HEAD
[0.8.0]: https://github.com/ifeanyi-ugwu/winston_logger_rs/compare/logform-v0.7.0...logform-v0.8.0
