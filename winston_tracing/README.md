# winston_tracing

![Crates.io](https://img.shields.io/crates/v/winston_tracing)
![docs.rs](https://img.shields.io/docsrs/winston_tracing)

Sends [`tracing`](https://docs.rs/tracing) events to
[winston](https://docs.rs/winston) transports: files, HTTP, MongoDB, or your own.
Each event carries the fields of the spans around it.

## Install

```toml
[dependencies]
tracing = "0.1"
tracing-subscriber = "0.3"
winston = "0.9"
winston_tracing = "0.2"
```

## Quick start

```rust
use tracing_subscriber::prelude::*;
use winston::{
    default_spawner,
    format::{json, timestamp, FinalizeExt},
    transports::File,
    WriteSink,
};
use winston_tracing::DirectLayer;

fn main() {
    let path = std::env::temp_dir().join("winston-tracing-quickstart.log");
    let layer = DirectLayer::builder(default_spawner())
        .format(timestamp().finalize(json()))
        .sink(WriteSink::new(std::io::stdout()))
        .transport(File::builder().filename(&path).build())
        .build();
    tracing_subscriber::registry().with(layer.clone()).init();

    let request = tracing::info_span!("request", request_id = "abc");
    request.in_scope(|| tracing::info!(user_id = 42, "user logged in"));

    layer.close();
}
```

Standard output and the file each get one line of JSON with the message, `user_id`,
`request_id`, `span` and the source location.

## Which layer

| | `DirectLayer` | `WinstonLayer` |
|---|---|---|
| Built from | a format and sinks | an existing `winston::Logger` |
| Level | one, set on the builder | the logger's, and each transport's own |
| Format | one for every sink | the logger's, and each transport's own |
| Reconfigured at runtime | no | yes, through the logger |
| Full queue | drops the newest entry | the transport's policy; a local one blocks |
| Entries for spans opening and closing | no | yes, with `with_span_events` |

Both run one worker per queued transport. Use `WinstonLayer` when the application
also logs through the same `Logger`, or needs one of the features in its column.

```rust,no_run
use std::sync::Arc;
use tracing_subscriber::prelude::*;
use winston::{default_spawner, transports::stdout, Logger};
use winston_tracing::{muted_spawner, prelude::*, SpanEvents};

let logger = Arc::new(
    Logger::builder()
        .level("info")
        .spawner(muted_spawner(default_spawner()))
        .transport(stdout())
        .build(),
);
tracing_subscriber::registry()
    .with(Arc::clone(&logger).layer().with_span_events(SpanEvents::default().on_close()))
    .init();

tracing::info!("started");
logger.close();
```

## What to know before you adopt it

**Shutdown.** An installed subscriber is never dropped. Keep a clone of the
`DirectLayer`, or an `Arc` of the `Logger`, and call `close()` before the process
exits, or queued entries are lost. On an async runtime use `close_async()`. It parks the
thread while a queue is full, so on a current-thread runtime give the transports workers
of their own, as `default_spawner` does. Workers sharing the runtime's only thread could
not empty the queue, and the call would hang.

**Levels.** A layer's level limits that layer alone. Other layers still see every
event, and spans of any level still contribute their fields. The cost is that `tracing`
evaluates verbose events this layer goes on to discard, and `tracing::enabled!` is true
at every level unless another layer says otherwise. Add a `LevelFilter` to the registry
to switch verbose events off for every layer. `tracing` caches that filter's answer, and
it caps the logger: raising the `Logger`'s level at runtime does not bring back events
the filter excludes.

```rust,no_run
use tracing_subscriber::{filter::LevelFilter, fmt, prelude::*};
use winston::{default_spawner, transports::File};
use winston_tracing::DirectLayer;

let errors = DirectLayer::builder(default_spawner())
    .level(LevelFilter::ERROR)
    .transport(File::builder().filename("errors.log").build())
    .build();
tracing_subscriber::registry()
    .with(LevelFilter::DEBUG)
    .with(errors.clone())
    .with(fmt::layer())
    .init();
```

**Fields.** An event's fields win over those of its spans, and a closer span wins over
an outer one. `target`, `module_path`, `file` and `line` give the event's source
location. A field of that name recorded on the event replaces it, and one recorded on a
span around the event does not. `module_path` appears only when it differs from
`target`. `span` is the name of the closest span, unless a `span` field was recorded.

A field named `level` becomes `meta_level`, because the entry has a level of its own, and
a span field named `message` becomes `meta_message`. An error is one string with its
sources, such as `query failed: connection refused`. Values JSON cannot hold, such as
NaN and 128-bit integers, are strings.

**The `log` crate.** Records bridged by `tracing-log` keep their own target and
location.

**Transports that use `tracing`.** An event a transport emits while writing is not
logged back to it, or to any other layer of this crate. `DirectLayer` arranges this
itself; a `Logger` needs `muted_spawner`, as above. Work a transport hands to another
task, such as an HTTP client's connection, is not covered. The
[`muted_spawner`](https://docs.rs/winston_tracing/latest/winston_tracing/fn.muted_spawner.html)
documentation shows how to exclude it by target.

Calling `Logger::log` or `Logger::flush` yourself is not covered either. If the logger
has a direct sink (`LoggerTransport::from_sink`) whose writer emits tracing events, and
`WinstonLayer` is installed, such a call deadlocks.

**Rust version.** Rust 1.88 or later.

**Dropped entries.** `DirectLayer::transport_stats` counts them per transport. For a
`Logger`, use `Logger::transport_stats`.

## More

- API docs: [docs.rs/winston_tracing](https://docs.rs/winston_tracing), or
  `cargo doc --open`.
- Transports, formats and `Logger`: [docs.rs/winston](https://docs.rs/winston).

## License

MIT
