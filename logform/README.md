# logform

[![Crates.io](https://img.shields.io/crates/v/logform)](https://crates.io/crates/logform)
[![docs.rs](https://img.shields.io/docsrs/logform)](https://docs.rs/logform)

Composable log formats for Rust, modelled on JavaScript's
[`logform`](https://github.com/winstonjs/logform). A format turns a log entry
into another value: add a timestamp, colour the level, drop an entry, or render
the entry as a string. Formats chain into a pipeline that the `winston` logger
runs for each transport.

```toml
[dependencies]
logform = "0.8"
```

Rust 1.88 or later (the oldest release the crate is built with).

## Quick start

```rust
use logform::{json, timestamp, FinalizeExt, LogInfo};

let format = timestamp().finalize(json());

let entry = format
    .apply(LogInfo::new("info", "User logged in").with_meta("user_id", 12345))
    .expect("no format dropped the entry");

// {"level":"info","message":"User logged in","timestamp":"2024-05-01T12:00:00.123Z","user_id":12345}
println!("{entry}");
assert!(entry.to_string().contains(r#""user_id":12345"#));
```

`timestamp()` is a transform: it takes a `LogInfo` and returns one with a
`timestamp` entry added. `json()` is a terminal format: it renders the entry to
a string. `finalize` joins the two into a `FormatPipeline`.

## Entries

A `LogInfo` has a `level`, a `message` and ordered `meta` entries:

```rust
use logform::LogInfo;
use serde_json::json;

let info = LogInfo::new("info", "User logged in")
    .with_meta("user_id", 12345)
    .with_meta("tags", json!(["a", "b"]));

assert_eq!(info.meta["user_id"], json!(12345));
assert_eq!(info.without_meta("tags").meta.len(), 1);
```

A metadata entry named `level` or `message` never replaces the entry's own
level or message. `json`, `simple`, `logstash` and `pretty_print` leave it out
of their output.

`LogInfo` parses from the JSON that `json()` writes and from the text form
`[LEVEL] message {key: value}`. One flat entry does not round-trip: when `meta`
is the only metadata key and holds an object, it is read as the nested form
`{level, message, meta}` and its keys become the metadata.

```rust
use logform::LogInfo;

let info: LogInfo = r#"{"level":"info","message":"hi","user":"alice"}"#.parse().unwrap();
assert_eq!(info.meta["user"], "alice");
```

The text form reads the last `{key: value, ...}` block on the line as
metadata. Values are quoted strings, numbers, `true`, `false`, `null`, nested
`{...}` and `[...]`, or bare text up to the next `,`:

```rust
use logform::LogInfo;

let info: LogInfo = "[INFO] use {x} then {k: 1, who: O'Brien, tags: [1, 2]}".parse().unwrap();
assert_eq!(info.message, "use {x} then");
assert_eq!(info.meta["k"], 1);
assert_eq!(info.meta["tags"], serde_json::json!([1, 2]));
```

Each `{`, from the left, is tried as the start of the block, and the first one
that reads cleanly to the end of the line is the block. Rules for a damaged
line:

- A trailing comma is ignored, an empty value is the empty string, and a pair
  without a colon is dropped. Neither discards the rest of the block.
- A `[` or `{` that is never closed makes its value bare text, and a missing
  final `}` is tolerated.
- Only whitespace and `. ; , }` may follow the block, and they are discarded:
  `m {a: 1}.` has `a`. Other trailing text means the candidate was not the
  block, and a line with no block is all message.
- A block with no readable pair other than `{}` is not a block, so `fn {x}`
  keeps its braces.
- A message that ends in `{a: 1}` is read as metadata. The text form cannot
  tell the two apart.
- Braces inside a bare value are part of it when they balance
  (`path: /users/{id}`, `dir: ${HOME}`). A lone `}` ends the block early:
  `m {a: x}, b: 2}` has no block.
- Balanced brackets inside a bare array item are part of it (`[a[1], 2]` has
  two items). A bare value directly under a key ends at the first comma.
- Objects and arrays nest 16 deep in the block. One nested further is read as text,
  unless it is valid JSON.
- Past 32 braces on a line, only the first 16, the last 16 and the brace
  closed by the last `}` are tried.
- A line that is a whole JSON value but not an object, such as `[1]` or
  `[true]`, is an error rather than a level. `[main]` reads as the level.
- With an unclosed `{` and a colon in the message (`cfg {name: x {a: 1}`), the
  first brace that reads to the end of the line is the block, so `name` is
  `x {a: 1`.
- A quote at the start of a key or value opens a string whenever a partner
  exists later on the line, even in another pair: `{a: 'tis, b: dogs'}` is one
  value. When other text follows the closing quote, as in `{a: 'x' y}`, the
  value is bare text and keeps its quotes.

The `serde` feature derives `Serialize` and `Deserialize` for `LogInfo` and
`Meta` and adds `to_bytes` and `from_bytes`.

## Formats and pipelines

`Format<In>` maps an input to `Option<Out>`. `None` drops the entry.

```rust
use logform::{Format, LogInfo};

struct IgnorePrivate;

impl Format<LogInfo> for IgnorePrivate {
    type Out = LogInfo;

    fn transform(&self, info: LogInfo) -> Option<LogInfo> {
        match info.meta.get("private") {
            Some(serde_json::Value::Bool(true)) => None,
            _ => Some(info),
        }
    }
}

assert!(IgnorePrivate.transform(LogInfo::new("info", "x")).is_some());
assert!(IgnorePrivate
    .transform(LogInfo::new("info", "x").with_meta("private", true))
    .is_none());
```

`chain` runs one format and then another on its output, so
`timestamp().chain(label())` type-checks and `json().chain(timestamp())` does
not. An `Option<F>` of a transform is a conditional transform, and an
`Arc<dyn Format<..>>` is a shared one.

### `finalize` or `chain`

End a pipeline with `finalize`:

```rust
use logform::{colorize, simple, timestamp, FinalizeExt, Format, LogInfo};

let format = timestamp().chain(colorize()).finalize(simple());
let entry = format.apply(LogInfo::new("info", "ready")).unwrap();
assert!(entry.to_string().starts_with("\x1b[32minfo\x1b[0m: ready"));
```

`finalize` keeps the transforms and the terminal as separate stages. A logger
runs a global format's transforms once per entry and the terminal once per
transport, so every transport sees the same timestamp and a structured
transport, which renders nothing, still gets the enrichment.

`chain` also accepts a terminal as its last step, and the result is a complete
format, but the logger cannot separate the stages. As a global format it
re-runs the whole chain for every rendering transport, so each stamps its own
timestamp and `ms` counts from the previous transport's call, and a structured
transport receives none of the chain's changes. Use `chain` for transforms and
`finalize` for the step that renders.

`into_pipeline()` makes a transform-only format a complete one, for a transport
that stores structured entries.

## Available formats

Transforms keep a `LogInfo`:

| Format | Effect |
|---|---|
| `timestamp()` | Adds `timestamp`. |
| `ms()` | Adds `ms`, the time since the previous entry, as `+250ms`. |
| `label()` | Adds a `label` entry, or prefixes the message with `[label]`. |
| `metadata()` | Moves entries under one key, optionally only some of them. |
| `align()` | Prefixes the message with a tab. |
| `pad_levels()` | Pads the message so levels of different length line up. |
| `colorize()` | Wraps the level, and optionally the message, in ANSI colour. |
| `uncolorize()` | Strips ANSI colour from the level and message. |
| `passthrough()` | Returns the entry unchanged. |

Terminals render a `LogInfo` to a string:

| Format | Output |
|---|---|
| `json()` | One JSON object, keys sorted, metadata beside `level` and `message`. |
| `simple()` | `level: message {"meta":"as json"}`. |
| `printf(fn)` | Whatever the closure returns. |
| `pretty_print()` | Multi-line, `util.inspect`-like, optionally coloured. |
| `logstash()` | `@message`, `@timestamp` and `@fields`. |
| `cli()` | Padded, coloured `level: message`, without metadata. |

### `timestamp`

The default value is RFC 3339 in UTC with millisecond precision
(`2024-05-01T12:00:00.123Z`). An entry that already has a `timestamp` keeps it.

A [`strftime`](https://docs.rs/chrono/latest/chrono/format/strftime/index.html)
pattern regenerates the value on every entry and is checked when you set it,
because a bad pattern would otherwise fail on a log call:

```rust
use logform::{timestamp, Format, LogInfo, TimeZone};

let ts = timestamp()
    .with_format("%Y-%m-%d %H:%M:%S")?
    .with_timezone(TimeZone::Local)
    .with_alias("time");

let info = ts.transform(LogInfo::new("info", "x")).unwrap();
assert_eq!(info.meta["time"], info.meta["timestamp"]);
assert!(timestamp().with_format("%Q").is_err());
# Ok::<(), logform::InvalidTimestampFormat>(())
```

Both the default and custom patterns use UTC unless you pick `TimeZone::Local`.
JS `logform` formats custom patterns in local time.

### `colorize`

```rust
use logform::{colorize, Format, LogInfo};
use serde_json::json;

let colors = colorize()
    .with_all(true)
    .with_color("error", "bold red")
    .with_color("audit", json!(["underline", "grey"]));

let out = colors.transform(LogInfo::new("error", "boom")).unwrap();
assert_eq!(out.level, "\x1b[1;31merror\x1b[0m");
```

`with_color` and `with_colors` take plain strings, the colour tables in
`logform::config` or `serde_json` values.

A colour is a space-separated string or an array of names: `black`, `red`,
`green`, `yellow`, `blue`, `magenta`, `cyan` and `white`, each also as
`bright_red` and as a background, `on_red` and `on_bright_red`; `grey` and
`gray` (bright black, foreground only); and the styles `bold`, `dim`,
`italic`, `underline`, `blink`, `inverse` and `strikethrough`. An
unknown name is reported on stderr and skipped, and a colour with no usable
name leaves the level's colour as it was. An empty string or array removes the
level's colour. The default colours cover the `rust` and
`cli` level sets in `logform::config`.

`colorize` always emits escape sequences. It sets no global state and ignores
`NO_COLOR` and whether stdout is a terminal; follow it with `uncolorize` for a
sink that must not receive them. Level lookups ignore colour that is already on
the level, so `pad_levels` and a second `colorize` can follow it.

### `pad_levels` and `cli`

```rust
use logform::{pad_levels, Format, LogInfo};

let padder = pad_levels().with_levels(["info", "error"]).with_filler("-");
let out = padder.transform(LogInfo::new("info", "ready")).unwrap();
assert_eq!(out.message, "--ready");
```

`with_levels` sets the column width, taken from its longest level. A level
outside the set is padded to that width, with at least one filler character.

`cli()` combines the padder and the colorizer and is configured with
`with_levels`, `with_filler`, `with_colors`, `with_all`, `with_level` and
`with_message`.

### `printf`

```rust
use logform::{printf, Finalizer, LogInfo};

let format = printf(|info| format!("{} - {}", info.level, info.message));
assert_eq!(format.finalize(&LogInfo::new("info", "hi")).unwrap(), "info - hi");
```

### `pretty_print`

Strings print in single quotes with `'`, backslashes and control characters
escaped, so a value cannot add a line to the output. Characters that reorder
text or print as nothing are written as `\u{202e}` and the like, in keys and
values alike: the soft hyphen (U+00AD), the combining grapheme joiner (U+034F),
the line and paragraph separators and bidirectional controls (U+061C,
U+200B to U+200F, U+2028 to U+202E, U+2060 to U+206F), the filler characters
(U+115F, U+1160, U+17B4, U+17B5, U+3164, U+FFA0), the Mongolian selectors
(U+180B to U+180F), the byte order mark (U+FEFF), the interlinear annotation
marks (U+FFF9 to U+FFFB) and the tag block (U+E0000 to U+E007F). Variation
selectors are kept.

A key prints bare when it is a plain word and in single quotes when it is
empty or holds whitespace, a control character, `:`, `,`, a quote, a backslash
or a bracket, so a key cannot read as two fields.

Colour sequences pass through only in the `level` and `message` values, the two
fields `colorize` writes, and only when every parameter is one `colorize`
emits, in plain decimal: reset, the styles above, and the 16 foreground and
background colours. A colour still open at the end of a value is closed with a
reset. Conceal (`ESC[8m`), extended colours (`ESC[38;5;Nm`), zero-padded codes
(`ESC[031m`), any other sequence, and
every sequence in a key or another value are printed with the escape character
as `\x1b`.

## Differences from JS `logform`

- `errors` and `splat` have no equivalent: metadata holds JSON values, so a
  format never receives an error object or a `util.format` argument list to
  unpack.
- `ms` prints `+250ms`, never `+2s`.
- A custom `timestamp` pattern uses `strftime` syntax and UTC by default.
- `json()` drops a metadata entry named `level` or `message`.

## Features

- `serde`: `Serialize` and `Deserialize` for `LogInfo` and `Meta`, `LogInfo::to_bytes` and
  `LogInfo::from_bytes`.

## Reference

API documentation is on [docs.rs](https://docs.rs/logform); build it locally
with `cargo doc --open -p logform`.

## License

Licensed under either the [Apache License, Version 2.0](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/LICENSE-APACHE) or the
[MIT license](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/LICENSE-MIT), at your option.
