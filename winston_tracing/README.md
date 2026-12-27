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
use winston::{transports::stdout, Logger};
use winston_tracing::{prelude::*, SpanEvents};

let logger = Arc::new(
    Logger::builder()
        .level("info")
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
exits, or queued entries are lost. On an async runtime use `close_async()`, which yields
while the transports drain; `close()` never returns on a current-thread runtime that also
runs the workers.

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
`target`. `span` is the name of the closest span, unless the event or that span has a
`span` field.

A field named `level` becomes `meta_level`, because the entry has a level of its own,
and a span field named `message` becomes `meta_message`. Recording both `level` and
`meta_level` on one event keeps only the last. An error is one string with its sources,
such as `query failed: connection refused`. Values JSON cannot hold, such as NaN and
128-bit integers, are strings.

**The `log` crate.** Records bridged by `tracing-log` keep their own target and
location.

**Transports that use `tracing`.** Transports emit events of their own while they write;
HTTP clients do. If those were logged, each write would cause the next. The layers of this
crate leave out every event and span entry that comes from a transport's worker, its
`on_error` hook, a `WriteSink`'s writer, or a format or sink the layer itself is running.
Other layers still see them, so put a `fmt` layer beside this one to watch a transport.

The check looks at the current thread. Work a transport hands to another thread or task,
such as `spawn_blocking` or an HTTP client's connection task, is not covered. It can
deadlock a `WinstonLayer`, or a `DirectLayer` given a `Queued` through `sink`: a transport
that awaits a helper thread never makes room in its full `Block` queue, and the helper
waits for that room to log its event. Exclude such work by target:

```rust,no_run
use tracing_subscriber::{filter::filter_fn, prelude::*};
use winston::default_spawner;
use winston_tracing::DirectLayer;

let layer = DirectLayer::builder(default_spawner()).build();
tracing_subscriber::registry()
    .with(layer.with_filter(filter_fn(|meta| !meta.target().starts_with("hyper"))))
    .init();
```

When the application calls `Logger::log` itself, events from the logger's formats and
from a `Sink` of your own are not recognised. A format's event is logged as one more
entry, and a sink that emits an event while it holds its lock deadlocks. If your `Sink`
runs a worker task of its own, events from that task are not recognised whoever logs the
entry; exclude them by target.

A transport cannot forward entries to these layers by emitting them as `tracing` events,
since they come from a worker. Hand them to the other `Logger` instead, and await
`log_async` (winston's `async-log` feature): from a worker, `Logger::log` never waits
for a full `Block` queue. It drops the entry and counts it in that transport's
`dropped_total`.

**Rust version.** Rust 1.88 or later.

**Dropped entries.** `DirectLayer::transport_stats` counts them per transport. For a
`Logger`, use `Logger::transport_stats`.

## More

- API docs: [docs.rs/winston_tracing](https://docs.rs/winston_tracing), or
  `cargo doc --open`.
- Transports, formats and `Logger`: [docs.rs/winston](https://docs.rs/winston).

## License

Licensed under either the [Apache License, Version 2.0](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/LICENSE-APACHE) or the
[MIT license](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/LICENSE-MIT), at your option.
